use core::str;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use std::{io::Write, net::SocketAddr, pin::Pin, str::FromStr, sync::Arc};

use axum::{http::HeaderMap, response::IntoResponse, Router};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use iprange::IpRange;
use opentelemetry::metrics::{Counter, Gauge, Histogram, MeterProvider as _, UpDownCounter};
use opentelemetry::KeyValue;
use opentelemetry_otlp::{Protocol, WithExportConfig};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, OwnedSemaphorePermit, RwLock, Semaphore};
use tokio_stream::StreamExt;

#[cfg(feature = "avif-decoder")]
mod avif_seq;
mod browsersafe;
mod cache;
mod connect_breaker;
mod image_test;
mod img;
mod mng;
mod source_cache;
mod ssrf;
mod svg;

use cache::{CacheKey, CacheResult, ResponseCache};

const HOST_THROTTLE_FALLBACK_COOLDOWN: Duration = Duration::from_secs(5);
const METRIC_HOST_OTHER: &str = "other";
const HOST_THROTTLE_DRAIN_MARGIN: Duration = Duration::from_millis(50);
const HOST_THROTTLE_MAX_COOLDOWN: Duration = Duration::from_secs(60);
const HOST_THROTTLE_IDLE_TTL: Duration = Duration::from_secs(60 * 60);
const HOST_THROTTLE_RECOVERY_SUCCESSES: u32 = 3;

fn default_host_throttle_queue_capacity() -> usize {
	64
}

fn default_host_throttle_recovery_drain_burst() -> u32 {
	5
}

fn default_host_throttle_observation_interval_ms() -> u64 {
	10_000
}

const PROACTIVE_SHADOW_MIN_UTILIZATION: f64 = 0.8;
const PROACTIVE_SHADOW_UNSAFE_RATE_MARGIN: f64 = 0.9;
const PROACTIVE_SHADOW_REQUIRED_QUALIFIED_WINDOWS: u32 = 3;
const PROACTIVE_SHADOW_FALLBACK_MIN_QUALIFIED_SAMPLES: u64 = 1_000;

fn default_proactive_target_reject_ratio() -> f64 {
	0.01
}

fn default_proactive_burst_recovery_quiet_period_secs() -> u64 {
	21_600
}

fn default_proactive_rate_recovery_quiet_period_secs() -> u64 {
	86_400
}

fn default_proactive_recovery_min_samples() -> u64 {
	1_000
}

fn default_proactive_burst_increase_step() -> u32 {
	1
}

fn default_proactive_estimated_limit_increase_step() -> f64 {
	0.05
}

fn default_proactive_rate_probe_observation_secs() -> u64 {
	3_600
}

fn default_proactive_burst_decrease_observation_secs() -> u64 {
	1_800
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProactiveThrottleMode {
	Shadow,
	WaitOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Wait429Config {
	window_secs: u64,
	min_samples: u64,
	max_ratio: f64,
	consecutive_threshold: u64,
	pause_secs: u64,
}

impl Default for Wait429Config {
	fn default() -> Self {
		Self {
			window_secs: 300,
			min_samples: 20,
			max_ratio: 0.05,
			consecutive_threshold: 3,
			pause_secs: 300,
		}
	}
}

struct WaitResponseBucket {
	started: Instant,
	responses: u64,
	rate_limited: u64,
}

#[derive(Default)]
struct Wait429State {
	buckets: VecDeque<WaitResponseBucket>,
	consecutive: u64,
	paused_until: Option<Instant>,
}

impl Wait429State {
	fn counts(&self, now: Instant, config: &Wait429Config) -> (u64, u64) {
		self.buckets
			.iter()
			.filter(|bucket| {
				now.saturating_duration_since(bucket.started)
					< Duration::from_secs(config.window_secs)
			})
			.fold((0_u64, 0_u64), |(responses, rate_limited), bucket| {
				(
					responses.saturating_add(bucket.responses),
					rate_limited.saturating_add(bucket.rate_limited),
				)
			})
	}

	fn observe(&mut self, status: reqwest::StatusCode, now: Instant, config: &Wait429Config) {
		while self.buckets.front().is_some_and(|bucket| {
			now.saturating_duration_since(bucket.started) >= Duration::from_secs(config.window_secs)
		}) {
			self.buckets.pop_front();
		}
		if self.buckets.is_empty() {
			self.consecutive = 0;
		}
		let rate_limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS;
		if self.buckets.back().is_none_or(|bucket| {
			now.saturating_duration_since(bucket.started) >= Duration::from_secs(1)
		}) {
			self.buckets.push_back(WaitResponseBucket {
				started: now,
				responses: 0,
				rate_limited: 0,
			});
		}
		let bucket = self.buckets.back_mut().unwrap();
		bucket.responses = bucket.responses.saturating_add(1);
		bucket.rate_limited = bucket.rate_limited.saturating_add(u64::from(rate_limited));
		self.consecutive = if rate_limited {
			self.consecutive.saturating_add(1)
		} else {
			0
		};
		let (responses, limited) = self.counts(now, config);
		if rate_limited
			&& ((responses >= config.min_samples
				&& limited as f64 / responses as f64 >= config.max_ratio)
				|| self.consecutive >= config.consecutive_threshold)
		{
			self.paused_until = Some(now + Duration::from_secs(config.pause_secs));
		}
	}

	fn pause_remaining(&self, now: Instant) -> Duration {
		self.paused_until
			.map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
	}
}

#[derive(Default, Serialize, Deserialize)]
struct SavedWait429State {
	buckets: VecDeque<(Duration, u64, u64)>,
	consecutive: u64,
	pause_remaining: Duration,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProactiveHostConfig {
	initial_requests_per_second: f64,
	#[serde(default)]
	initial_estimated_limit: Option<f64>,
	min_requests_per_second: f64,
	max_requests_per_second: f64,
	burst: u32,
	decrease_factor: f64,
	increase_step: f64,
	increase_interval_secs: u64,
	quiet_period_secs: u64,
	#[serde(default = "default_proactive_target_reject_ratio")]
	target_reject_ratio: f64,
	#[serde(default = "default_proactive_burst_recovery_quiet_period_secs")]
	burst_recovery_quiet_period_secs: u64,
	#[serde(default = "default_proactive_rate_recovery_quiet_period_secs")]
	rate_recovery_quiet_period_secs: u64,
	#[serde(default = "default_proactive_recovery_min_samples")]
	recovery_min_samples: u64,
	#[serde(default = "default_proactive_burst_increase_step")]
	burst_increase_step: u32,
	#[serde(default = "default_proactive_burst_decrease_observation_secs")]
	burst_decrease_observation_secs: u64,
	#[serde(default = "default_proactive_estimated_limit_increase_step")]
	estimated_limit_increase_step: f64,
	#[serde(default = "default_proactive_rate_probe_observation_secs")]
	rate_probe_observation_secs: u64,
	#[serde(default = "default_proactive_recovery_min_samples")]
	rate_probe_min_samples: u64,
	#[serde(default)]
	wait_429: Wait429Config,
	mode: ProactiveThrottleMode,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HostThrottleConfig {
	requests_per_second: f64,
	burst: u32,
	max_wait_ms: u64,
	max_hosts: usize,
	#[serde(default = "default_host_throttle_queue_capacity")]
	queue_capacity: usize,
	#[serde(default)]
	observation_hosts: Vec<String>,
	#[serde(default = "default_host_throttle_observation_interval_ms")]
	observation_interval_ms: u64,
	#[serde(default)]
	proactive_hosts: HashMap<String, ProactiveHostConfig>,
	#[serde(default)]
	proactive_state_path: Option<PathBuf>,
	/// Pace for releasing requests queued during 429 recovery once it ends; 0 disables pacing.
	#[serde(default)]
	recovery_drain_rate_per_second: f64,
	#[serde(default = "default_host_throttle_recovery_drain_burst")]
	recovery_drain_burst: u32,
	/// Send a request that could not get a send slot within its wait budget instead of
	/// answering 503, unless the host is still in its 429 cooldown.
	#[serde(default)]
	fail_open_on_wait_timeout: bool,
}

#[derive(Serialize, Deserialize)]
struct ProactiveStateFile {
	version: u32,
	hosts: HashMap<String, SavedProactiveState>,
}

#[derive(Serialize, Deserialize)]
struct SavedRateProbeObservation {
	elapsed: Option<Duration>,
	initial_sample_count: u64,
}

#[derive(Serialize, Deserialize)]
struct SavedProactiveState {
	rate_per_second: f64,
	estimated_limit: f64,
	learned_burst: u32,
	sample_count: u64,
	qualified_sample_count: u64,
	qualified_windows_since_increase: u32,
	rate_limit_episodes: u64,
	burst_samples: VecDeque<u32>,
	recovery_sample_count: u64,
	recovery_rejected: u64,
	recovery_constrained_2xx: u64,
	stable_elapsed: Duration,
	burst_blocking_429_elapsed: Duration,
	rate_blocking_429_elapsed: Duration,
	increase_elapsed: Duration,
	burst_adjustment_elapsed: Duration,
	cooldown_remaining: Duration,
	#[serde(default)]
	wait_429: Option<SavedWait429State>,
	#[serde(default)]
	rate_probe: Option<SavedRateProbeObservation>,
	#[serde(default)]
	burst_low_target_elapsed: Option<Duration>,
}

impl SavedProactiveState {
	fn capture(shadow: &ProactiveShadowState, now: Instant) -> Self {
		Self {
			rate_per_second: shadow.rate_per_second,
			estimated_limit: shadow.estimated_limit,
			learned_burst: shadow.learned_burst,
			sample_count: shadow.sample_count,
			qualified_sample_count: shadow.qualified_sample_count,
			qualified_windows_since_increase: shadow.qualified_windows_since_increase,
			rate_limit_episodes: shadow.rate_limit_episodes,
			burst_samples: shadow.burst_samples.clone(),
			recovery_sample_count: shadow.recovery_sample_count,
			recovery_rejected: shadow.recovery_rejected,
			recovery_constrained_2xx: shadow.recovery_constrained_2xx,
			stable_elapsed: now.saturating_duration_since(shadow.stable_since),
			burst_blocking_429_elapsed: now
				.saturating_duration_since(shadow.last_burst_blocking_429),
			rate_blocking_429_elapsed: now.saturating_duration_since(shadow.last_rate_blocking_429),
			increase_elapsed: now.saturating_duration_since(shadow.last_increase),
			burst_adjustment_elapsed: now.saturating_duration_since(shadow.last_burst_adjustment),
			cooldown_remaining: shadow.cooldown_until.saturating_duration_since(now),
			burst_low_target_elapsed: shadow
				.burst_low_target_since
				.map(|since| now.saturating_duration_since(since)),
			rate_probe: shadow
				.rate_probe
				.as_ref()
				.map(|probe| SavedRateProbeObservation {
					elapsed: probe
						.started
						.map(|started| now.saturating_duration_since(started)),
					initial_sample_count: probe.initial_sample_count,
				}),
			wait_429: Some(SavedWait429State {
				buckets: shadow
					.wait_429
					.buckets
					.iter()
					.map(|bucket| {
						(
							now.saturating_duration_since(bucket.started),
							bucket.responses,
							bucket.rate_limited,
						)
					})
					.collect(),
				consecutive: shadow.wait_429.consecutive,
				pause_remaining: shadow.wait_429.pause_remaining(now),
			}),
		}
	}

	fn restore(self, shadow: &mut ProactiveShadowState, now: Instant, wait_config: &Wait429Config) {
		shadow.rate_per_second = self.rate_per_second;
		shadow.estimated_limit = self.estimated_limit;
		shadow.learned_burst = self.learned_burst;
		shadow.tokens = 0.0;
		shadow.sample_count = self.sample_count;
		shadow.qualified_sample_count = self.qualified_sample_count;
		shadow.qualified_windows_since_increase = self.qualified_windows_since_increase;
		shadow.rate_limit_episodes = self.rate_limit_episodes;
		shadow.burst_samples = self.burst_samples;
		shadow.recovery_sample_count = self.recovery_sample_count;
		shadow.recovery_rejected = self.recovery_rejected;
		shadow.recovery_constrained_2xx = self.recovery_constrained_2xx;
		shadow.stable_since = now.checked_sub(self.stable_elapsed).unwrap_or(now);
		shadow.last_burst_blocking_429 = now
			.checked_sub(self.burst_blocking_429_elapsed)
			.unwrap_or(now);
		shadow.last_rate_blocking_429 = now
			.checked_sub(self.rate_blocking_429_elapsed)
			.unwrap_or(now);
		shadow.last_increase = now.checked_sub(self.increase_elapsed).unwrap_or(now);
		shadow.last_burst_adjustment = now
			.checked_sub(self.burst_adjustment_elapsed)
			.unwrap_or(now);
		shadow.cooldown_until = now.checked_add(self.cooldown_remaining).unwrap_or(now);
		shadow.burst_low_target_since = self
			.burst_low_target_elapsed
			.and_then(|elapsed| now.checked_sub(elapsed));
		shadow.rate_probe = self.rate_probe.map(|probe| RateProbeObservation {
			started: probe.elapsed.and_then(|elapsed| now.checked_sub(elapsed)),
			initial_sample_count: probe.initial_sample_count,
		});
		if let Some(saved) = self.wait_429 {
			shadow.wait_429.buckets = saved
				.buckets
				.into_iter()
				.filter(|(age, _, _)| *age < Duration::from_secs(wait_config.window_secs))
				.filter_map(|(age, responses, rate_limited)| {
					now.checked_sub(age).map(|started| WaitResponseBucket {
						started,
						responses,
						rate_limited,
					})
				})
				.collect();
			shadow.wait_429.consecutive = if shadow.wait_429.buckets.is_empty() {
				0
			} else {
				saved.consecutive
			};
			shadow.wait_429.paused_until = now.checked_add(
				saved
					.pause_remaining
					.min(Duration::from_secs(wait_config.pause_secs)),
			);
		} else {
			shadow.last_rate_blocking_429 = shadow.last_burst_blocking_429;
			shadow.wait_429 = Wait429State::default();
		}
	}
}

#[derive(Default)]
struct HostThrottleWindow {
	sends: u64,
	responses_2xx: u64,
	responses_429: u64,
	responses_other: u64,
	throttled: u64,
	rejected: u64,
	wait_ms: u64,
	queue_peak: usize,
	shadow_passed: u64,
	shadow_passed_2xx: u64,
	shadow_waited: u64,
	shadow_waited_2xx: u64,
	shadow_rejected: u64,
	shadow_rejected_2xx: u64,
	shadow_wait_ms: u64,
	shadow_queue_peak: usize,
	shadow_passed_responses: u64,
	shadow_waited_responses: u64,
	shadow_rejected_responses: u64,
	shadow_passed_429: u64,
	shadow_waited_429: u64,
	shadow_rejected_429: u64,
	stale_instead_of_wait: u64,
	stale_instead_of_reject: u64,
	stale_instead_of_cooldown: u64,
	drain_waited: u64,
	drain_fail_open: u64,
	fail_open_sends: u64,
	fail_open_2xx: u64,
	fail_open_429: u64,
}

struct RateProbeObservation {
	started: Option<Instant>,
	initial_sample_count: u64,
}

impl RateProbeObservation {
	fn ready(&self, now: Instant, sample_count: u64, config: &ProactiveHostConfig) -> bool {
		self.started.is_some_and(|started| {
			now.saturating_duration_since(started)
				>= Duration::from_secs(config.rate_probe_observation_secs)
				&& sample_count.saturating_sub(self.initial_sample_count)
					>= config.rate_probe_min_samples
		})
	}
}

struct ProactiveShadowState {
	rate_per_second: f64,
	estimated_limit: f64,
	learned_burst: u32,
	tokens: f64,
	last_refill: Instant,
	stable_since: Instant,
	last_burst_blocking_429: Instant,
	last_rate_blocking_429: Instant,
	cooldown_until: Instant,
	last_increase: Instant,
	last_burst_adjustment: Instant,
	sample_count: u64,
	qualified_sample_count: u64,
	qualified_windows_since_increase: u32,
	rate_limit_episodes: u64,
	burst_bucket_started: Instant,
	burst_bucket_count: u32,
	burst_samples: VecDeque<u32>,
	recovery_sample_count: u64,
	recovery_rejected: u64,
	recovery_constrained_2xx: u64,
	last_recovery_log: Option<Instant>,
	wait_429: Wait429State,
	rate_probe: Option<RateProbeObservation>,
	burst_low_target_since: Option<Instant>,
}

struct HostThrottleState {
	tokens: f64,
	rate_per_second: f64,
	last_refill: Instant,
	cooldown_until: Instant,
	consecutive_429: u32,
	recovery_successes: u32,
	last_seen: Instant,
	recovering: bool,
	/// Requests queued during recovery are still being released at the drain pace.
	draining: bool,
	drain_tokens: f64,
	drain_last_refill: Instant,
	gate: Arc<AsyncMutex<()>>,
	queue_slots: Arc<Semaphore>,
	deadline_slots: Arc<Semaphore>,
	deadline_last_send: Option<Instant>,
	window: HostThrottleWindow,
	proactive_shadow: Option<ProactiveShadowState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProactiveShadowDecision {
	Pass,
	Wait,
	Reject,
}

struct HostThrottlePermit {
	waited: Duration,
	throttled: bool,
	shadow_decision: Option<ProactiveShadowDecision>,
	prefer_stale: bool,
	_gate: Option<OwnedMutexGuard<()>>,
	_deadline_slot: Option<OwnedSemaphorePermit>,
}

impl HostThrottlePermit {
	fn is_deadline_fallback(&self) -> bool {
		self._deadline_slot.is_some()
	}
}

#[derive(Debug)]
struct HostThrottleRejection {
	waited: Duration,
	retry_after: Duration,
	shadow_decision: Option<ProactiveShadowDecision>,
}

#[derive(Clone, Copy)]
enum DeadlineFallbackContext {
	Initial,
	Upstream429Retry,
	ConnectRetry,
}

impl DeadlineFallbackContext {
	fn timeout_result(self) -> &'static str {
		match self {
			Self::Initial => "initial_timeout",
			Self::Upstream429Retry => "429_retry_timeout",
			Self::ConnectRetry => "connect_retry_timeout",
		}
	}
}

struct HostThrottle {
	max_rate_per_second: f64,
	min_rate_per_second: f64,
	burst: f64,
	max_wait: Duration,
	max_hosts: usize,
	queue_capacity: usize,
	recovery_drain_rate_per_second: f64,
	recovery_drain_burst: f64,
	fail_open_on_wait_timeout: bool,
	observation_hosts: HashSet<String>,
	observation_interval: Duration,
	proactive_hosts: HashMap<String, ProactiveHostConfig>,
	states: AsyncMutex<HashMap<String, HostThrottleState>>,
	proactive_state_path: Option<PathBuf>,
	persistence_lock: AsyncMutex<()>,
}

struct HostThrottleObservation {
	host: String,
	sends: u64,
	responses_2xx: u64,
	responses_429: u64,
	responses_other: u64,
	throttled: u64,
	rejected: u64,
	wait_ms: u64,
	queue_depth: usize,
	queue_peak: usize,
	rate_per_second: f64,
	tokens: f64,
	cooldown_remaining_ms: u64,
	recovering: bool,
	shadow_enabled: bool,
	proactive_wait_only: bool,
	shadow_passed: u64,
	shadow_passed_2xx: u64,
	shadow_waited: u64,
	shadow_waited_2xx: u64,
	shadow_rejected: u64,
	shadow_rejected_2xx: u64,
	shadow_wait_ms: u64,
	shadow_queue_peak: usize,
	shadow_rate_per_second: f64,
	shadow_tokens: f64,
	shadow_passed_responses: u64,
	shadow_waited_responses: u64,
	shadow_rejected_responses: u64,
	shadow_passed_429: u64,
	shadow_waited_429: u64,
	shadow_rejected_429: u64,
	stale_instead_of_wait: u64,
	stale_instead_of_reject: u64,
	stale_instead_of_cooldown: u64,
	drain_waited: u64,
	drain_fail_open: u64,
	fail_open_sends: u64,
	fail_open_2xx: u64,
	fail_open_429: u64,
}

impl HostThrottle {
	fn new(config: &HostThrottleConfig) -> Result<Self, String> {
		if !config.requests_per_second.is_finite() || config.requests_per_second <= 0.0 {
			return Err("host_throttle.requests_per_second must be greater than 0".to_owned());
		}
		if config.burst == 0 {
			return Err("host_throttle.burst must be greater than 0".to_owned());
		}
		if config.max_wait_ms == 0 {
			return Err("host_throttle.max_wait_ms must be greater than 0".to_owned());
		}
		if config.max_hosts == 0 {
			return Err("host_throttle.max_hosts must be greater than 0".to_owned());
		}
		if config.queue_capacity == 0 {
			return Err("host_throttle.queue_capacity must be greater than 0".to_owned());
		}
		if config.observation_interval_ms == 0 {
			return Err("host_throttle.observation_interval_ms must be greater than 0".to_owned());
		}
		if !config.recovery_drain_rate_per_second.is_finite()
			|| config.recovery_drain_rate_per_second < 0.0
		{
			return Err(
				"host_throttle.recovery_drain_rate_per_second must be 0 or greater".to_owned(),
			);
		}
		if config.recovery_drain_burst == 0 {
			return Err("host_throttle.recovery_drain_burst must be greater than 0".to_owned());
		}
		if config
			.proactive_state_path
			.as_ref()
			.is_some_and(|path| path.as_os_str().is_empty())
		{
			return Err("host_throttle.proactive_state_path must not be empty".to_owned());
		}
		let mut proactive_hosts = HashMap::with_capacity(config.proactive_hosts.len());
		for (configured_host, proactive) in &config.proactive_hosts {
			let host = configured_host.trim().to_ascii_lowercase();
			if host.is_empty() || host.contains("://") || host.contains('/') || host.contains(':') {
				return Err(format!(
					"host_throttle.proactive_hosts key must be a hostname without scheme, path, or port: {configured_host}"
				));
			}
			if proactive_hosts.contains_key(&host) {
				return Err(format!(
					"host_throttle.proactive_hosts contains duplicate normalized host: {host}"
				));
			}
			let initial_estimated_limit = proactive
				.initial_estimated_limit
				.unwrap_or(proactive.max_requests_per_second);
			if !proactive.initial_requests_per_second.is_finite()
				|| !initial_estimated_limit.is_finite()
				|| !proactive.min_requests_per_second.is_finite()
				|| !proactive.max_requests_per_second.is_finite()
				|| proactive.min_requests_per_second <= 0.0
				|| proactive.initial_requests_per_second < proactive.min_requests_per_second
				|| proactive.initial_requests_per_second > proactive.max_requests_per_second
				|| initial_estimated_limit < proactive.initial_requests_per_second
				|| initial_estimated_limit > proactive.max_requests_per_second
			{
				return Err(format!(
					"host_throttle.proactive_hosts.{host} rates must satisfy 0 < min <= initial <= initial estimated limit <= max"
				));
			}
			if proactive.burst == 0 {
				return Err(format!(
					"host_throttle.proactive_hosts.{host}.burst must be greater than 0"
				));
			}
			if !proactive.decrease_factor.is_finite()
				|| proactive.decrease_factor <= 0.0
				|| proactive.decrease_factor >= 1.0
			{
				return Err(format!(
					"host_throttle.proactive_hosts.{host}.decrease_factor must be between 0 and 1"
				));
			}
			if !proactive.increase_step.is_finite() || proactive.increase_step <= 0.0 {
				return Err(format!(
					"host_throttle.proactive_hosts.{host}.increase_step must be greater than 0"
				));
			}
			if proactive.increase_interval_secs == 0 || proactive.quiet_period_secs == 0 {
				return Err(format!(
					"host_throttle.proactive_hosts.{host} intervals must be greater than 0"
				));
			}
			if !proactive.target_reject_ratio.is_finite()
				|| proactive.target_reject_ratio < 0.0
				|| proactive.target_reject_ratio >= 1.0
			{
				return Err(format!(
					"host_throttle.proactive_hosts.{host}.target_reject_ratio must be between 0 (inclusive) and 1 (exclusive)"
				));
			}
			if proactive.burst_recovery_quiet_period_secs == 0
				|| proactive.rate_recovery_quiet_period_secs == 0
				|| proactive.recovery_min_samples == 0
				|| proactive.burst_increase_step == 0
				|| proactive.burst_decrease_observation_secs == 0
				|| !proactive.estimated_limit_increase_step.is_finite()
				|| proactive.estimated_limit_increase_step <= 0.0
				|| proactive.rate_probe_observation_secs == 0
				|| proactive.rate_probe_min_samples == 0
			{
				return Err(format!(
					"host_throttle.proactive_hosts.{host} recovery settings must be greater than 0"
				));
			}
			let wait = &proactive.wait_429;
			if wait.window_secs == 0
				|| wait.window_secs > 3_600
				|| wait.min_samples == 0
				|| !wait.max_ratio.is_finite()
				|| wait.max_ratio <= 0.0
				|| wait.max_ratio > 1.0
				|| wait.consecutive_threshold == 0
				|| wait.pause_secs == 0
				|| wait.pause_secs > 86_400
			{
				return Err(format!("host_throttle.proactive_hosts.{host}.wait_429 requires window_secs in 1..=3600, positive sample and consecutive thresholds, max_ratio in (0, 1], and pause_secs in 1..=86400"));
			}
			proactive_hosts.insert(host, proactive.clone());
		}
		let mut throttle = Self::with_limits(
			config.requests_per_second,
			config.burst,
			Duration::from_millis(config.max_wait_ms),
			config.max_hosts,
			config.queue_capacity,
		);
		throttle.observation_hosts = config
			.observation_hosts
			.iter()
			.map(|host| host.trim().to_ascii_lowercase())
			.filter(|host| !host.is_empty())
			.collect();
		throttle
			.observation_hosts
			.extend(proactive_hosts.keys().cloned());
		throttle.observation_interval = Duration::from_millis(config.observation_interval_ms);
		throttle.recovery_drain_rate_per_second = config.recovery_drain_rate_per_second;
		throttle.recovery_drain_burst = f64::from(config.recovery_drain_burst);
		throttle.fail_open_on_wait_timeout = config.fail_open_on_wait_timeout;
		throttle.proactive_hosts = proactive_hosts;
		throttle.proactive_state_path = config.proactive_state_path.clone();
		throttle.restore_proactive_states();
		Ok(throttle)
	}

	fn restore_proactive_states(&mut self) {
		let Some(path) = self.proactive_state_path.as_ref() else {
			return;
		};
		let saved = match std::fs::read(path) {
			Ok(bytes) => serde_json::from_slice::<ProactiveStateFile>(&bytes)
				.map_err(|error| error.to_string()),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
			Err(error) => Err(error.to_string()),
		};
		let saved = match saved {
			Ok(saved) if saved.version == 1 => saved,
			Ok(_) => {
				tracing::warn!(path = %path.display(), "unsupported proactive state version; using configured initial values");
				return;
			}
			Err(error) => {
				tracing::warn!(path = %path.display(), %error, "failed to load proactive state; using configured initial values");
				return;
			}
		};
		let now = Instant::now();
		let mut states = HashMap::new();
		for (host, saved) in saved.hosts {
			let Some(config) = self.proactive_hosts.get(&host) else {
				continue;
			};
			if !saved.rate_per_second.is_finite()
				|| !saved.estimated_limit.is_finite()
				|| saved.rate_per_second < config.min_requests_per_second
				|| saved.rate_per_second > saved.estimated_limit
				|| saved.estimated_limit > config.max_requests_per_second
				|| saved.learned_burst == 0
				|| u64::from(saved.learned_burst)
					> (self.queue_capacity as u64).max(u64::from(config.burst))
				|| saved.burst_samples.len() > 300
				|| saved.qualified_sample_count > saved.sample_count
				|| saved.recovery_rejected > saved.recovery_sample_count
				|| saved
					.rate_probe
					.as_ref()
					.is_some_and(|probe| probe.initial_sample_count > saved.sample_count)
				|| saved.wait_429.as_ref().is_some_and(|wait| {
					wait.buckets.len() > 3_601
						|| wait
							.buckets
							.iter()
							.any(|(_, responses, limited)| limited > responses)
						|| wait
							.buckets
							.iter()
							.zip(wait.buckets.iter().skip(1))
							.any(|(older, newer)| older.0 < newer.0)
				}) {
				tracing::warn!(
					host,
					"invalid or incompatible proactive state; using configured initial values"
				);
				continue;
			}
			let state = self.state_for_host(&mut states, &host, now);
			if let Some(shadow) = state.proactive_shadow.as_mut() {
				saved.restore(shadow, now, &config.wait_429);
				tracing::info!(
					host,
					safe_rate = shadow.rate_per_second,
					estimated_limit = shadow.estimated_limit,
					burst = shadow.learned_burst,
					sample_count = shadow.sample_count,
					qualified_sample_count = shadow.qualified_sample_count,
					rate_limit_episodes = shadow.rate_limit_episodes,
					"proactive_learning_restored"
				);
			}
		}
		self.states = AsyncMutex::new(states);
	}

	async fn persist_proactive_states(&self) -> std::io::Result<()> {
		let Some(path) = self.proactive_state_path.as_ref() else {
			return Ok(());
		};
		let _persistence = self.persistence_lock.lock().await;
		let saved = {
			let states = self.states.lock().await;
			let now = Instant::now();
			ProactiveStateFile {
				version: 1,
				hosts: states
					.iter()
					.filter_map(|(host, state)| {
						state
							.proactive_shadow
							.as_ref()
							.map(|shadow| (host.clone(), SavedProactiveState::capture(shadow, now)))
					})
					.collect(),
			}
		};
		let bytes = serde_json::to_vec(&saved).map_err(std::io::Error::other)?;
		let parent = path
			.parent()
			.filter(|parent| !parent.as_os_str().is_empty())
			.unwrap_or(Path::new("."));
		tokio::fs::create_dir_all(parent).await?;
		let mut temporary = path.as_os_str().to_os_string();
		temporary.push(".tmp");
		let temporary = PathBuf::from(temporary);
		let mut file = tokio::fs::File::create(&temporary).await?;
		tokio::io::AsyncWriteExt::write_all(&mut file, &bytes).await?;
		file.sync_all().await?;
		drop(file);
		tokio::fs::rename(&temporary, path).await?;
		tokio::fs::File::open(parent).await?.sync_all().await?;
		Ok(())
	}

	fn with_limits(
		rate_per_second: f64,
		burst: u32,
		max_wait: Duration,
		max_hosts: usize,
		queue_capacity: usize,
	) -> Self {
		Self {
			max_rate_per_second: rate_per_second,
			min_rate_per_second: rate_per_second.min(0.25),
			burst: f64::from(burst),
			max_wait,
			max_hosts,
			queue_capacity,
			recovery_drain_rate_per_second: 0.0,
			recovery_drain_burst: f64::from(default_host_throttle_recovery_drain_burst()),
			fail_open_on_wait_timeout: false,
			observation_hosts: HashSet::new(),
			observation_interval: Duration::from_millis(
				default_host_throttle_observation_interval_ms(),
			),
			proactive_hosts: HashMap::new(),
			states: AsyncMutex::new(HashMap::new()),
			proactive_state_path: None,
			persistence_lock: AsyncMutex::new(()),
		}
	}

	fn host_key(url: &reqwest::Url) -> Option<String> {
		url.host_str().map(str::to_ascii_lowercase)
	}

	/// Host label for metrics: only hosts named in the config keep their name,
	/// so the label set stays bounded.
	fn metric_host(&self, url: &reqwest::Url) -> String {
		Self::host_key(url)
			.filter(|host| {
				self.proactive_hosts.contains_key(host) || self.observation_hosts.contains(host)
			})
			.unwrap_or_else(|| METRIC_HOST_OTHER.to_owned())
	}

	fn state_for_host<'a>(
		&self,
		states: &'a mut HashMap<String, HostThrottleState>,
		host: &str,
		now: Instant,
	) -> &'a mut HostThrottleState {
		if !states.contains_key(host) && states.len() >= self.max_hosts {
			states.retain(|_, state| now.duration_since(state.last_seen) < HOST_THROTTLE_IDLE_TTL);
			if states.len() >= self.max_hosts {
				if let Some(oldest) = states
					.iter()
					.min_by_key(|(_, state)| state.last_seen)
					.map(|(host, _)| host.clone())
				{
					states.remove(&oldest);
				}
			}
		}
		states
			.entry(host.to_owned())
			.or_insert_with(|| HostThrottleState {
				proactive_shadow: self.proactive_hosts.get(host).map(|config| {
					let initial_estimated_limit = config
						.initial_estimated_limit
						.unwrap_or(config.max_requests_per_second);
					tracing::info!(
						host,
						old_safe_rate = 0.0,
						new_safe_rate = config.initial_requests_per_second,
						old_estimated_limit = 0.0,
						new_estimated_limit = initial_estimated_limit,
						old_burst = 0,
						new_burst = config.burst,
						confidence = 0.0,
						sample_count = 0,
						qualified_sample_count = 0,
						qualified_windows_since_increase = 0,
						rate_limit_episodes = 0,
						reason = "initialized",
						"proactive_learning_adjusted"
					);
					ProactiveShadowState {
						rate_per_second: config.initial_requests_per_second,
						estimated_limit: initial_estimated_limit,
						learned_burst: config.burst,
						tokens: f64::from(config.burst),
						last_refill: now,
						stable_since: now,
						last_burst_blocking_429: now,
						last_rate_blocking_429: now,
						cooldown_until: now,
						last_increase: now,
						last_burst_adjustment: now,
						sample_count: 0,
						qualified_sample_count: 0,
						qualified_windows_since_increase: 0,
						rate_limit_episodes: 0,
						burst_bucket_started: now,
						burst_bucket_count: 0,
						burst_samples: VecDeque::with_capacity(300),
						recovery_sample_count: 0,
						recovery_rejected: 0,
						recovery_constrained_2xx: 0,
						last_recovery_log: None,
						wait_429: Wait429State::default(),
						rate_probe: None,
						burst_low_target_since: None,
					}
				}),
				tokens: self.burst,
				rate_per_second: self.max_rate_per_second,
				last_refill: now,
				cooldown_until: now,
				consecutive_429: 0,
				recovery_successes: 0,
				last_seen: now,
				recovering: false,
				draining: false,
				drain_tokens: 0.0,
				drain_last_refill: now,
				gate: Arc::new(AsyncMutex::new(())),
				queue_slots: Arc::new(Semaphore::new(self.queue_capacity)),
				deadline_slots: Arc::new(Semaphore::new(1)),
				deadline_last_send: None,
				window: HostThrottleWindow::default(),
			})
	}

	/// While draining after recovery, a request that cannot be queued in time is sent
	/// instead of rejected, so pacing never adds failures.
	async fn drain_fail_open(
		&self,
		host: &str,
		waited: Duration,
		shadow_decision: Option<ProactiveShadowDecision>,
	) -> Option<HostThrottlePermit> {
		let mut states = self.states.lock().await;
		let state = states.get_mut(host)?;
		if state.recovering || !state.draining {
			return None;
		}
		state.window.drain_fail_open = state.window.drain_fail_open.saturating_add(1);
		state.window.sends = state.window.sends.saturating_add(1);
		state.window.throttled = state.window.throttled.saturating_add(1);
		state.window.wait_ms = state
			.window
			.wait_ms
			.saturating_add(waited.as_millis() as u64);
		Some(HostThrottlePermit {
			waited,
			throttled: true,
			shadow_decision,
			prefer_stale: false,
			_gate: None,
			_deadline_slot: None,
		})
	}

	/// Decides whether a request whose wait budget ran out is sent without a send slot,
	/// and counts it if so. During a cooldown the host still answers 429, so sending
	/// would only add load and prolong the recovery.
	async fn try_fail_open(&self, url: &reqwest::Url) -> bool {
		if !self.fail_open_on_wait_timeout {
			return false;
		}
		let Some(host) = Self::host_key(url) else {
			return false;
		};
		let mut states = self.states.lock().await;
		let now = Instant::now();
		let state = self.state_for_host(&mut states, &host, now);
		if now < state.cooldown_until {
			return false;
		}
		state.window.sends = state.window.sends.saturating_add(1);
		state.window.fail_open_sends = state.window.fail_open_sends.saturating_add(1);
		true
	}

	async fn record_fail_open_response(&self, url: &reqwest::Url, status: reqwest::StatusCode) {
		let Some(host) = Self::host_key(url) else {
			return;
		};
		let mut states = self.states.lock().await;
		let Some(state) = states.get_mut(&host) else {
			return;
		};
		if status.is_success() {
			state.window.fail_open_2xx = state.window.fail_open_2xx.saturating_add(1);
		} else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
			state.window.fail_open_429 = state.window.fail_open_429.saturating_add(1);
		}
	}

	fn observation_interval(&self) -> Option<Duration> {
		(!self.observation_hosts.is_empty()).then_some(self.observation_interval)
	}

	async fn record_rejection(&self, host: &str, waited: Duration) {
		if let Some(state) = self.states.lock().await.get_mut(host) {
			state.window.rejected = state.window.rejected.saturating_add(1);
			state.window.wait_ms = state
				.window
				.wait_ms
				.saturating_add(waited.as_millis() as u64);
		}
	}

	fn proactive_confidence(shadow: &ProactiveShadowState) -> f64 {
		let sample_confidence = (shadow.qualified_sample_count as f64 / 10_000.0).min(1.0);
		let episode_confidence = (shadow.rate_limit_episodes as f64 / 20.0).min(1.0);
		sample_confidence * (0.25 + 0.75 * episode_confidence)
	}

	fn log_proactive_adjustment(
		host: &str,
		shadow: &ProactiveShadowState,
		old_rate: f64,
		old_estimated_limit: f64,
		old_burst: u32,
		reason: &'static str,
	) {
		if old_rate == shadow.rate_per_second
			&& old_estimated_limit == shadow.estimated_limit
			&& old_burst == shadow.learned_burst
		{
			return;
		}
		tracing::info!(
			host,
			old_safe_rate = old_rate,
			new_safe_rate = shadow.rate_per_second,
			old_estimated_limit,
			new_estimated_limit = shadow.estimated_limit,
			old_burst,
			new_burst = shadow.learned_burst,
			confidence = Self::proactive_confidence(shadow),
			sample_count = shadow.sample_count,
			qualified_sample_count = shadow.qualified_sample_count,
			qualified_windows_since_increase = shadow.qualified_windows_since_increase,
			rate_limit_episodes = shadow.rate_limit_episodes,
			reason,
			"proactive_learning_adjusted"
		);
	}

	fn push_burst_sample(shadow: &mut ProactiveShadowState, sample: u32) {
		if sample == 0 {
			return;
		}
		if shadow.burst_samples.len() == 300 {
			shadow.burst_samples.pop_front();
		}
		shadow.burst_samples.push_back(sample);
	}

	fn log_proactive_recovery_deferred(
		host: &str,
		shadow: &mut ProactiveShadowState,
		config: &ProactiveHostConfig,
		window: &HostThrottleWindow,
		now: Instant,
		observed_burst_target: u32,
		has_load_evidence: bool,
	) {
		let decisions = window
			.shadow_passed
			.saturating_add(window.shadow_waited)
			.saturating_add(window.shadow_rejected);
		let has_activity = decisions > 0
			|| window.shadow_passed_responses > 0
			|| window.shadow_waited_responses > 0
			|| window.shadow_rejected_responses > 0
			|| window.shadow_passed_2xx > 0
			|| window.shadow_waited_2xx > 0
			|| window.shadow_rejected_2xx > 0
			|| window.responses_429 > 0;
		if !has_activity
			|| shadow
				.last_recovery_log
				.is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(60))
		{
			return;
		}
		let quiet_remaining = Duration::from_secs(config.quiet_period_secs)
			.saturating_sub(now.saturating_duration_since(shadow.stable_since));
		let burst_quiet_remaining = Duration::from_secs(config.burst_recovery_quiet_period_secs)
			.saturating_sub(now.saturating_duration_since(shadow.last_burst_blocking_429));
		let rate_quiet_remaining = Duration::from_secs(config.rate_recovery_quiet_period_secs)
			.saturating_sub(now.saturating_duration_since(shadow.last_rate_blocking_429));
		let burst_adjustment_remaining = Duration::from_secs(config.increase_interval_secs)
			.saturating_sub(now.saturating_duration_since(shadow.last_burst_adjustment));
		let increase_remaining = Duration::from_secs(config.increase_interval_secs)
			.saturating_sub(now.saturating_duration_since(shadow.last_increase));
		let reject_ratio = if shadow.recovery_sample_count == 0 {
			0.0
		} else {
			shadow.recovery_rejected as f64 / shadow.recovery_sample_count as f64
		};
		let mut common = Vec::new();
		if !quiet_remaining.is_zero() {
			common.push("quiet_period");
		}
		if shadow.recovery_sample_count < config.recovery_min_samples {
			common.push("insufficient_recovery_samples");
		}
		if reject_ratio <= config.target_reject_ratio {
			common.push("reject_pressure_below_target");
		}
		if shadow.recovery_constrained_2xx == 0 {
			common.push("no_constrained_2xx");
		}
		let mut burst_blockers = common.clone();
		if shadow.burst_samples.len() < 10 {
			burst_blockers.push("insufficient_burst_samples");
		}
		if !burst_quiet_remaining.is_zero() {
			burst_blockers.push("burst_429_quiet_period");
		}
		if !burst_adjustment_remaining.is_zero() {
			burst_blockers.push("burst_adjustment_interval");
		}
		if shadow.burst_samples.len() >= 10 && observed_burst_target <= shadow.learned_burst {
			burst_blockers.push("burst_target_reached");
		}
		let mut rate_blockers = common;
		let mut decrease_blockers = Vec::new();
		if !quiet_remaining.is_zero() {
			decrease_blockers.push("quiet_period");
		}
		if shadow.burst_samples.len() < 60 {
			decrease_blockers.push("insufficient_burst_samples");
		}
		if observed_burst_target.saturating_add(2) >= shadow.learned_burst {
			decrease_blockers.push("burst_target_not_low");
		}
		if !burst_adjustment_remaining.is_zero() {
			decrease_blockers.push("burst_adjustment_interval");
		}
		let decrease_remaining = if shadow.burst_samples.len() >= 60
			&& observed_burst_target.saturating_add(2) < shadow.learned_burst
		{
			Duration::from_secs(config.burst_decrease_observation_secs).saturating_sub(
				shadow
					.burst_low_target_since
					.map_or(Duration::ZERO, |since| now.saturating_duration_since(since)),
			)
		} else {
			Duration::ZERO
		};
		if !decrease_remaining.is_zero() {
			decrease_blockers.push("burst_decrease_observation_period");
		}
		if observed_burst_target > shadow.learned_burst {
			rate_blockers.push("burst_recovery_pending");
		}
		if !rate_quiet_remaining.is_zero() {
			rate_blockers.push("rate_429_quiet_period");
		}
		if !shadow.wait_429.pause_remaining(now).is_zero() {
			rate_blockers.push("wait_429_short_term_pause");
		}
		let (probe_pending, probe_remaining, probe_samples) =
			shadow
				.rate_probe
				.as_ref()
				.map_or((false, Duration::ZERO, 0), |probe| {
					let elapsed = probe.started.map_or(Duration::ZERO, |started| {
						now.saturating_duration_since(started)
					});
					let samples = if probe.started.is_some() {
						shadow
							.sample_count
							.saturating_sub(probe.initial_sample_count)
					} else {
						0
					};
					(
						probe.started.is_none(),
						Duration::from_secs(config.rate_probe_observation_secs)
							.saturating_sub(elapsed),
						samples,
					)
				});
		if probe_pending {
			rate_blockers.push("rate_probe_target_pending");
		} else if shadow.rate_probe.is_some() {
			if !probe_remaining.is_zero() {
				rate_blockers.push("rate_probe_observation_period");
			}
			if probe_samples < config.rate_probe_min_samples {
				rate_blockers.push("insufficient_rate_probe_samples");
			}
		}
		if shadow.estimated_limit >= config.max_requests_per_second {
			rate_blockers.push("max_rate_reached");
		}
		let mut safe_rate_blockers = Vec::new();
		if !quiet_remaining.is_zero() {
			safe_rate_blockers.push("quiet_period");
		}
		if window.shadow_passed_2xx == 0 {
			safe_rate_blockers.push("no_passed_2xx");
		}
		if !has_load_evidence {
			safe_rate_blockers.push("no_load_evidence");
		}
		if shadow.qualified_windows_since_increase < PROACTIVE_SHADOW_REQUIRED_QUALIFIED_WINDOWS {
			safe_rate_blockers.push("insufficient_qualified_windows");
		}
		if !increase_remaining.is_zero() {
			safe_rate_blockers.push("increase_interval");
		}
		if shadow.rate_per_second >= shadow.estimated_limit {
			safe_rate_blockers.push("estimated_limit_reached");
		}
		if shadow.rate_per_second >= config.max_requests_per_second {
			safe_rate_blockers.push("max_rate_reached");
		}
		let reasons = |blockers: Vec<&str>| {
			if blockers.is_empty() {
				"eligible".to_owned()
			} else {
				blockers.join(",")
			}
		};
		let (wait_responses, wait_429_responses) = shadow.wait_429.counts(now, &config.wait_429);
		tracing::info!(
			host,
			phase = "before_adjustment",
			burst_blockers = %reasons(burst_blockers),
			burst_decrease_blockers = %reasons(decrease_blockers),
			burst_decrease_pending = shadow.burst_low_target_since.is_some(),
			burst_decrease_remaining_secs = decrease_remaining.as_secs_f64(),
			burst_decrease_observation_secs = config.burst_decrease_observation_secs,
			rate_limit_blockers = %reasons(rate_blockers),
			safe_rate_blockers = %reasons(safe_rate_blockers),
			safe_rate = shadow.rate_per_second,
			estimated_limit = shadow.estimated_limit,
			max_rate = config.max_requests_per_second,
			learned_burst = shadow.learned_burst,
			observed_burst_target,
			recovery_sample_count = shadow.recovery_sample_count,
			recovery_min_samples = config.recovery_min_samples,
			reject_ratio,
			target_reject_ratio = config.target_reject_ratio,
			constrained_2xx = shadow.recovery_constrained_2xx,
			burst_sample_count = shadow.burst_samples.len(),
			qualified_windows = shadow.qualified_windows_since_increase,
			required_qualified_windows = PROACTIVE_SHADOW_REQUIRED_QUALIFIED_WINDOWS,
			passed_2xx = window.shadow_passed_2xx,
			has_load_evidence,
			quiet_remaining_secs = quiet_remaining.as_secs_f64(),
			burst_quiet_remaining_secs = burst_quiet_remaining.as_secs_f64(),
			rate_quiet_remaining_secs = rate_quiet_remaining.as_secs_f64(),
			burst_adjustment_remaining_secs = burst_adjustment_remaining.as_secs_f64(),
			increase_remaining_secs = increase_remaining.as_secs_f64(),
			wait_response_count = wait_responses,
			wait_429_count = wait_429_responses,
			wait_429_ratio = if wait_responses == 0 { 0.0 } else { wait_429_responses as f64 / wait_responses as f64 },
			wait_429_consecutive = if wait_responses == 0 { 0 } else { shadow.wait_429.consecutive },
			wait_429_pause_remaining_secs = shadow.wait_429.pause_remaining(now).as_secs_f64(),
			wait_429_window_secs = config.wait_429.window_secs,
			wait_429_min_samples = config.wait_429.min_samples,
			wait_429_max_ratio = config.wait_429.max_ratio,
			wait_429_consecutive_threshold = config.wait_429.consecutive_threshold,
			wait_429_pause_secs = config.wait_429.pause_secs,
			rate_probe_active = shadow.rate_probe.is_some(),
			rate_probe_target_pending = probe_pending,
			rate_probe_remaining_secs = probe_remaining.as_secs_f64(),
			rate_probe_new_samples = probe_samples,
			rate_probe_min_samples = config.rate_probe_min_samples,
			rate_probe_observation_secs = config.rate_probe_observation_secs,
			"proactive_recovery_deferred"
		);
		shadow.last_recovery_log = Some(now);
	}

	fn adapt_proactive_shadow_window(
		host: &str,
		state: &mut HostThrottleState,
		config: &ProactiveHostConfig,
		window: &HostThrottleWindow,
		now: Instant,
		queue_capacity: usize,
		observation_interval: Duration,
	) {
		let Some(shadow) = &mut state.proactive_shadow else {
			return;
		};
		if now.duration_since(shadow.burst_bucket_started) >= Duration::from_secs(1) {
			Self::push_burst_sample(shadow, shadow.burst_bucket_count);
			shadow.burst_bucket_started = now;
			shadow.burst_bucket_count = 0;
		}

		let decisions = window
			.shadow_passed
			.saturating_add(window.shadow_waited)
			.saturating_add(window.shadow_rejected);
		let constrained = window.shadow_waited.saturating_add(window.shadow_rejected);
		let available_requests = shadow.rate_per_second * observation_interval.as_secs_f64();
		let utilization = if available_requests <= f64::EPSILON {
			0.0
		} else {
			decisions as f64 / available_requests
		};
		let has_load_evidence = constrained > 0 || utilization >= PROACTIVE_SHADOW_MIN_UTILIZATION;
		shadow.recovery_sample_count = shadow.recovery_sample_count.saturating_add(decisions);
		shadow.recovery_rejected = shadow
			.recovery_rejected
			.saturating_add(window.shadow_rejected);
		shadow.recovery_constrained_2xx = shadow
			.recovery_constrained_2xx
			.saturating_add(window.shadow_waited_2xx)
			.saturating_add(window.shadow_rejected_2xx);
		if has_load_evidence {
			shadow.qualified_sample_count = shadow
				.qualified_sample_count
				.saturating_add(window.shadow_passed_2xx);
			if window.shadow_passed_2xx > 0 {
				shadow.qualified_windows_since_increase =
					shadow.qualified_windows_since_increase.saturating_add(1);
			}
		}

		let max_burst = u32::try_from(queue_capacity).unwrap_or(u32::MAX).max(1);
		let observed_burst_target = if shadow.burst_samples.len() >= 10 {
			let mut samples: Vec<u32> = shadow.burst_samples.iter().copied().collect();
			samples.sort_unstable();
			let index = ((samples.len() - 1) * 95) / 100;
			((f64::from(samples[index]) * 1.25).ceil() as u32).clamp(1, max_burst)
		} else {
			shadow.learned_burst
		};
		if shadow.burst_samples.len() >= 60
			&& observed_burst_target.saturating_add(2) < shadow.learned_burst
		{
			shadow.burst_low_target_since.get_or_insert(now);
		} else {
			shadow.burst_low_target_since = None;
		}
		Self::log_proactive_recovery_deferred(
			host,
			shadow,
			config,
			window,
			now,
			observed_burst_target,
			has_load_evidence,
		);
		if now.duration_since(shadow.stable_since) < Duration::from_secs(config.quiet_period_secs) {
			return;
		}
		let old_rate = shadow.rate_per_second;
		let old_estimated_limit = shadow.estimated_limit;
		let old_burst = shadow.learned_burst;
		let mut reason = "stable_increase";
		let adjustment_interval = Duration::from_secs(config.increase_interval_secs);
		let reject_ratio = if shadow.recovery_sample_count == 0 {
			0.0
		} else {
			shadow.recovery_rejected as f64 / shadow.recovery_sample_count as f64
		};
		let has_reject_pressure = shadow.recovery_sample_count >= config.recovery_min_samples
			&& reject_ratio > config.target_reject_ratio
			&& shadow.recovery_constrained_2xx > 0;
		if shadow.burst_samples.len() >= 10 {
			if has_reject_pressure
				&& now.duration_since(shadow.last_burst_blocking_429)
					>= Duration::from_secs(config.burst_recovery_quiet_period_secs)
				&& now.duration_since(shadow.last_burst_adjustment) >= adjustment_interval
				&& observed_burst_target > shadow.learned_burst
			{
				shadow.learned_burst = shadow
					.learned_burst
					.saturating_add(config.burst_increase_step)
					.min(observed_burst_target)
					.min(max_burst);
				shadow.last_burst_adjustment = now;
				shadow.burst_low_target_since = None;
				shadow.recovery_sample_count = 0;
				shadow.recovery_rejected = 0;
				shadow.recovery_constrained_2xx = 0;
				reason = "reject_pressure_burst_probe";
			} else if shadow.burst_samples.len() >= 60
				&& now.duration_since(shadow.last_burst_adjustment) >= adjustment_interval
				&& observed_burst_target.saturating_add(2) < shadow.learned_burst
				&& shadow.burst_low_target_since.is_some_and(|since| {
					now.saturating_duration_since(since)
						>= Duration::from_secs(config.burst_decrease_observation_secs)
				}) {
				shadow.learned_burst = shadow.learned_burst.saturating_sub(1).max(1);
				shadow.last_burst_adjustment = now;
				shadow.burst_low_target_since = None;
				reason = "observed_burst";
			}
		}

		if has_reject_pressure
			&& shadow.recovery_sample_count >= config.recovery_min_samples
			&& observed_burst_target <= shadow.learned_burst
			&& now.duration_since(shadow.last_rate_blocking_429)
				>= Duration::from_secs(config.rate_recovery_quiet_period_secs)
			&& shadow.wait_429.pause_remaining(now).is_zero()
			&& shadow
				.rate_probe
				.as_ref()
				.is_none_or(|probe| probe.ready(now, shadow.sample_count, config))
			&& shadow.estimated_limit < config.max_requests_per_second
		{
			shadow.estimated_limit = (shadow.estimated_limit
				+ config.estimated_limit_increase_step)
				.min(config.max_requests_per_second);
			shadow.rate_probe = Some(RateProbeObservation {
				started: None,
				initial_sample_count: shadow.sample_count,
			});
			shadow.recovery_sample_count = 0;
			shadow.recovery_rejected = 0;
			shadow.recovery_constrained_2xx = 0;
			reason = "reject_pressure_rate_probe";
		}

		if window.shadow_passed_2xx > 0
			&& has_load_evidence
			&& shadow.qualified_windows_since_increase
				>= PROACTIVE_SHADOW_REQUIRED_QUALIFIED_WINDOWS
			&& now.duration_since(shadow.last_increase) >= adjustment_interval
		{
			shadow.rate_per_second = (shadow.rate_per_second + config.increase_step)
				.min(shadow.estimated_limit)
				.min(config.max_requests_per_second);
			shadow.last_increase = now;
			shadow.qualified_windows_since_increase = 0;
		}

		shadow.tokens = shadow.tokens.min(f64::from(shadow.learned_burst));
		if let Some(probe) = shadow.rate_probe.as_mut() {
			if probe.started.is_none() && shadow.rate_per_second >= shadow.estimated_limit {
				probe.started = Some(now);
				probe.initial_sample_count = shadow.sample_count;
			}
		}
		Self::log_proactive_adjustment(
			host,
			shadow,
			old_rate,
			old_estimated_limit,
			old_burst,
			reason,
		);
	}

	fn observe_proactive_shadow_request(
		state: &mut HostThrottleState,
		config: &ProactiveHostConfig,
		now: Instant,
		max_wait: Duration,
		queue_capacity: usize,
	) -> Option<ProactiveShadowDecision> {
		if !matches!(
			config.mode,
			ProactiveThrottleMode::Shadow | ProactiveThrottleMode::WaitOnly
		) {
			return None;
		}
		let (Some(shadow), window) = (&mut state.proactive_shadow, &mut state.window) else {
			return None;
		};
		shadow.sample_count = shadow.sample_count.saturating_add(1);
		if now.duration_since(shadow.burst_bucket_started) >= Duration::from_secs(1) {
			Self::push_burst_sample(shadow, shadow.burst_bucket_count);
			shadow.burst_bucket_started = now;
			shadow.burst_bucket_count = 0;
		}
		shadow.burst_bucket_count = shadow.burst_bucket_count.saturating_add(1);
		let refill_seconds = now
			.saturating_duration_since(shadow.last_refill)
			.as_secs_f64();
		shadow.tokens = (shadow.tokens + refill_seconds * shadow.rate_per_second)
			.min(f64::from(shadow.learned_burst));
		shadow.last_refill = now;

		if shadow.tokens >= 1.0 {
			shadow.tokens -= 1.0;
			window.shadow_passed = window.shadow_passed.saturating_add(1);
			return Some(ProactiveShadowDecision::Pass);
		}

		let wait = Duration::try_from_secs_f64((1.0 - shadow.tokens) / shadow.rate_per_second)
			.unwrap_or(Duration::MAX);
		let queued = (-shadow.tokens).ceil().max(0.0) as usize;
		if wait <= max_wait && queued < queue_capacity {
			shadow.tokens -= 1.0;
			window.shadow_waited = window.shadow_waited.saturating_add(1);
			window.shadow_wait_ms = window
				.shadow_wait_ms
				.saturating_add(wait.as_millis() as u64);
			window.shadow_queue_peak = window
				.shadow_queue_peak
				.max((-shadow.tokens).ceil().max(0.0) as usize);
			Some(ProactiveShadowDecision::Wait)
		} else {
			window.shadow_rejected = window.shadow_rejected.saturating_add(1);
			Some(ProactiveShadowDecision::Reject)
		}
	}

	fn observe_proactive_shadow_response(
		host: &str,
		state: &mut HostThrottleState,
		config: &ProactiveHostConfig,
		status: reqwest::StatusCode,
		now: Instant,
		incident_cooldown: Duration,
		decision: Option<ProactiveShadowDecision>,
	) {
		if !matches!(
			config.mode,
			ProactiveThrottleMode::Shadow | ProactiveThrottleMode::WaitOnly
		) || decision.is_none()
		{
			return;
		}
		let (responses, rate_limited) = match decision {
			Some(ProactiveShadowDecision::Pass) => (
				&mut state.window.shadow_passed_responses,
				&mut state.window.shadow_passed_429,
			),
			Some(ProactiveShadowDecision::Wait) => (
				&mut state.window.shadow_waited_responses,
				&mut state.window.shadow_waited_429,
			),
			Some(ProactiveShadowDecision::Reject) => (
				&mut state.window.shadow_rejected_responses,
				&mut state.window.shadow_rejected_429,
			),
			None => return,
		};
		*responses = responses.saturating_add(1);
		if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
			*rate_limited = rate_limited.saturating_add(1);
		}
		if status.is_success() {
			match decision {
				Some(ProactiveShadowDecision::Pass) => {
					state.window.shadow_passed_2xx =
						state.window.shadow_passed_2xx.saturating_add(1);
				}
				Some(ProactiveShadowDecision::Wait) => {
					state.window.shadow_waited_2xx =
						state.window.shadow_waited_2xx.saturating_add(1);
				}
				Some(ProactiveShadowDecision::Reject) => {
					state.window.shadow_rejected_2xx =
						state.window.shadow_rejected_2xx.saturating_add(1);
				}
				None => {}
			}
		}
		let Some(shadow) = &mut state.proactive_shadow else {
			return;
		};
		if decision == Some(ProactiveShadowDecision::Wait) {
			shadow.wait_429.observe(status, now, &config.wait_429);
			return;
		}
		if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
			if decision != Some(ProactiveShadowDecision::Pass) {
				return;
			}
			shadow.last_burst_blocking_429 = now;
			shadow.last_rate_blocking_429 = now;
			shadow.rate_probe = None;
			shadow.burst_low_target_since = None;
			shadow.stable_since = now;
			shadow.recovery_sample_count = 0;
			shadow.recovery_rejected = 0;
			shadow.recovery_constrained_2xx = 0;
			shadow.burst_samples.clear();
			if now >= shadow.cooldown_until {
				let old_rate = shadow.rate_per_second;
				let old_estimated_limit = shadow.estimated_limit;
				let old_burst = shadow.learned_burst;
				shadow.rate_per_second = (shadow.rate_per_second * config.decrease_factor)
					.max(config.min_requests_per_second);
				shadow.estimated_limit = shadow
					.estimated_limit
					.min(old_rate * PROACTIVE_SHADOW_UNSAFE_RATE_MARGIN)
					.max(config.min_requests_per_second);
				shadow.learned_burst = ((f64::from(shadow.learned_burst) * config.decrease_factor)
					.floor() as u32)
					.max(1);
				shadow.tokens = 0.0;
				shadow.last_refill = now;
				shadow.cooldown_until = now + incident_cooldown;
				shadow.last_burst_adjustment = now;
				shadow.rate_limit_episodes = shadow.rate_limit_episodes.saturating_add(1);
				shadow.qualified_windows_since_increase = 0;
				shadow.burst_samples.clear();
				Self::log_proactive_adjustment(
					host,
					shadow,
					old_rate,
					old_estimated_limit,
					old_burst,
					"upstream_429",
				);
			}
		}
	}

	async fn take_observations(&self) -> Vec<HostThrottleObservation> {
		let mut states = self.states.lock().await;
		let now = Instant::now();
		let mut observations = Vec::with_capacity(self.observation_hosts.len());
		for host in &self.observation_hosts {
			let Some(state) = states.get_mut(host) else {
				continue;
			};
			let window = std::mem::take(&mut state.window);
			if let Some(config) = self.proactive_hosts.get(host) {
				Self::adapt_proactive_shadow_window(
					host,
					state,
					config,
					&window,
					now,
					self.queue_capacity,
					self.observation_interval,
				);
			}
			let queue_depth = self.queue_capacity - state.queue_slots.available_permits();
			let has_activity = window.sends > 0
				|| window.shadow_passed_responses > 0
				|| window.shadow_waited_responses > 0
				|| window.shadow_rejected_responses > 0
				|| window.responses_2xx > 0
				|| window.responses_429 > 0
				|| window.responses_other > 0
				|| window.throttled > 0
				|| window.rejected > 0
				|| window.wait_ms > 0
				|| queue_depth > 0
				|| window.shadow_passed > 0
				|| window.shadow_waited > 0
				|| window.shadow_rejected > 0
				|| window.shadow_wait_ms > 0
				|| window.stale_instead_of_wait > 0
				|| window.stale_instead_of_reject > 0
				|| window.stale_instead_of_cooldown > 0
				|| window.drain_waited > 0
				|| window.drain_fail_open > 0
				|| window.fail_open_sends > 0;
			if !has_activity {
				continue;
			}
			let shadow = state.proactive_shadow.as_ref();
			let proactive_wait_only = self
				.proactive_hosts
				.get(host)
				.is_some_and(|config| config.mode == ProactiveThrottleMode::WaitOnly);
			observations.push(HostThrottleObservation {
				host: host.clone(),
				sends: window.sends,
				responses_2xx: window.responses_2xx,
				responses_429: window.responses_429,
				responses_other: window.responses_other,
				throttled: window.throttled,
				rejected: window.rejected,
				wait_ms: window.wait_ms,
				queue_depth,
				queue_peak: window.queue_peak,
				rate_per_second: state.rate_per_second,
				tokens: state.tokens,
				cooldown_remaining_ms: state
					.cooldown_until
					.saturating_duration_since(now)
					.as_millis() as u64,
				recovering: state.recovering,
				shadow_enabled: shadow.is_some(),
				proactive_wait_only,
				shadow_passed: window.shadow_passed,
				shadow_passed_2xx: window.shadow_passed_2xx,
				shadow_waited: window.shadow_waited,
				shadow_waited_2xx: window.shadow_waited_2xx,
				shadow_rejected: window.shadow_rejected,
				shadow_rejected_2xx: window.shadow_rejected_2xx,
				shadow_wait_ms: window.shadow_wait_ms,
				shadow_queue_peak: window.shadow_queue_peak,
				shadow_rate_per_second: shadow.map_or(0.0, |shadow| shadow.rate_per_second),
				shadow_tokens: shadow.map_or(0.0, |shadow| shadow.tokens),
				shadow_passed_responses: window.shadow_passed_responses,
				shadow_waited_responses: window.shadow_waited_responses,
				shadow_rejected_responses: window.shadow_rejected_responses,
				shadow_passed_429: window.shadow_passed_429,
				shadow_waited_429: window.shadow_waited_429,
				shadow_rejected_429: window.shadow_rejected_429,
				stale_instead_of_wait: window.stale_instead_of_wait,
				stale_instead_of_reject: window.stale_instead_of_reject,
				stale_instead_of_cooldown: window.stale_instead_of_cooldown,
				drain_waited: window.drain_waited,
				drain_fail_open: window.drain_fail_open,
				fail_open_sends: window.fail_open_sends,
				fail_open_2xx: window.fail_open_2xx,
				fail_open_429: window.fail_open_429,
			});
		}
		drop(states);
		if let Err(error) = self.persist_proactive_states().await {
			tracing::warn!(%error, "failed to persist proactive learning state");
		}
		observations
	}

	async fn acquire(
		&self,
		url: &reqwest::Url,
		wait_budget: Duration,
	) -> Result<HostThrottlePermit, HostThrottleRejection> {
		self.acquire_with_limit(url, wait_budget, self.max_wait, None, false)
			.await
	}

	async fn acquire_preferring_stale(
		&self,
		url: &reqwest::Url,
		wait_budget: Duration,
		stale_available: bool,
	) -> Result<HostThrottlePermit, HostThrottleRejection> {
		self.acquire_with_limit(url, wait_budget, self.max_wait, None, stale_available)
			.await
	}

	async fn acquire_for_recovery(
		&self,
		url: &reqwest::Url,
		wait_budget: Duration,
		shadow_decision: Option<ProactiveShadowDecision>,
	) -> Result<HostThrottlePermit, HostThrottleRejection> {
		self.acquire_with_limit(url, wait_budget, wait_budget, Some(shadow_decision), false)
			.await
	}

	fn deadline_fallback_rate(&self, state: &HostThrottleState) -> f64 {
		let shadow_rate = state.proactive_shadow.as_ref().and_then(|shadow| {
			(shadow.qualified_sample_count >= PROACTIVE_SHADOW_FALLBACK_MIN_QUALIFIED_SAMPLES
				&& shadow.rate_limit_episodes > 0)
				.then_some(shadow.rate_per_second)
		});
		self.max_rate_per_second
			.min(state.rate_per_second)
			.min(shadow_rate.unwrap_or(f64::INFINITY))
	}

	async fn acquire_for_deadline_fallback(
		&self,
		url: &reqwest::Url,
		wait_budget: Duration,
		shadow_decision: Option<ProactiveShadowDecision>,
	) -> Result<HostThrottlePermit, HostThrottleRejection> {
		let Some(host) = Self::host_key(url) else {
			return Ok(HostThrottlePermit {
				waited: Duration::ZERO,
				throttled: false,
				shadow_decision: None,
				prefer_stale: false,
				_gate: None,
				_deadline_slot: None,
			});
		};
		let started = Instant::now();
		let deadline_slots = {
			let mut states = self.states.lock().await;
			let now = Instant::now();
			self.state_for_host(&mut states, &host, now)
				.deadline_slots
				.clone()
		};
		let deadline_slot =
			match tokio::time::timeout(wait_budget, deadline_slots.acquire_owned()).await {
				Ok(Ok(slot)) => slot,
				_ => {
					let waited = started.elapsed();
					self.record_rejection(&host, waited).await;
					return Err(HostThrottleRejection {
						waited,
						retry_after: Duration::from_secs_f64(1.0 / self.max_rate_per_second),
						shadow_decision,
					});
				}
			};
		loop {
			let sleep_for = {
				let mut states = self.states.lock().await;
				let now = Instant::now();
				let state = self.state_for_host(&mut states, &host, now);
				let interval = Duration::from_secs_f64(1.0 / self.deadline_fallback_rate(state));
				let rate_ready_at = state
					.deadline_last_send
					.map_or(now, |last_send| last_send + interval);
				let ready_at = rate_ready_at.max(state.cooldown_until);
				if ready_at <= now {
					let waited = started.elapsed();
					state.deadline_last_send = Some(now);
					state.last_seen = now;
					state.window.sends = state.window.sends.saturating_add(1);
					state.window.throttled = state.window.throttled.saturating_add(1);
					state.window.wait_ms = state
						.window
						.wait_ms
						.saturating_add(waited.as_millis() as u64);
					None
				} else {
					Some(ready_at.saturating_duration_since(now))
				}
			};
			let Some(sleep_for) = sleep_for else {
				return Ok(HostThrottlePermit {
					waited: started.elapsed(),
					throttled: true,
					shadow_decision,
					prefer_stale: false,
					_gate: None,
					_deadline_slot: Some(deadline_slot),
				});
			};
			let elapsed = started.elapsed();
			let remaining = wait_budget.saturating_sub(elapsed);
			if sleep_for > remaining || remaining.is_zero() {
				self.record_rejection(&host, elapsed).await;
				return Err(HostThrottleRejection {
					waited: elapsed,
					retry_after: sleep_for.max(Duration::from_secs(1)),
					shadow_decision,
				});
			}
			tokio::time::sleep(sleep_for).await;
		}
	}

	async fn acquire_with_limit(
		&self,
		url: &reqwest::Url,
		wait_budget: Duration,
		wait_limit: Duration,
		inherited_shadow_decision: Option<Option<ProactiveShadowDecision>>,
		stale_available: bool,
	) -> Result<HostThrottlePermit, HostThrottleRejection> {
		let Some(host) = Self::host_key(url) else {
			return Ok(HostThrottlePermit {
				waited: Duration::ZERO,
				throttled: false,
				shadow_decision: None,
				prefer_stale: false,
				_gate: None,
				_deadline_slot: None,
			});
		};

		let started = Instant::now();
		let max_wait = wait_limit.min(wait_budget);
		let proactive_config = self.proactive_hosts.get(&host).cloned();
		let (gate, queue_slots, retry_after, shadow_decision, proactive_wait) = {
			let mut states = self.states.lock().await;
			let now = Instant::now();
			let state = self.state_for_host(&mut states, &host, now);
			state.last_seen = now;
			let shadow_wait_before = state.window.shadow_wait_ms;
			let shadow_decision = if let Some(decision) = inherited_shadow_decision {
				decision
			} else if let Some(config) = &proactive_config {
				Self::observe_proactive_shadow_request(
					state,
					config,
					now,
					max_wait,
					self.queue_capacity,
				)
			} else {
				None
			};
			let wait_only = inherited_shadow_decision.is_none()
				&& proactive_config
					.as_ref()
					.is_some_and(|config| config.mode == ProactiveThrottleMode::WaitOnly);
			if wait_only && stale_available {
				let counter = match shadow_decision {
					Some(ProactiveShadowDecision::Wait) => {
						// No upstream send follows, so return the token the Wait decision reserved.
						if let Some(shadow) = state.proactive_shadow.as_mut() {
							shadow.tokens += 1.0;
						}
						Some(&mut state.window.stale_instead_of_wait)
					}
					Some(ProactiveShadowDecision::Reject) => {
						Some(&mut state.window.stale_instead_of_reject)
					}
					_ => None,
				};
				if let Some(counter) = counter {
					*counter = counter.saturating_add(1);
					return Ok(HostThrottlePermit {
						waited: Duration::ZERO,
						throttled: false,
						shadow_decision,
						prefer_stale: true,
						_gate: None,
						_deadline_slot: None,
					});
				}
			}
			let proactive_wait =
				if wait_only && shadow_decision == Some(ProactiveShadowDecision::Wait) {
					Duration::from_millis(
						state
							.window
							.shadow_wait_ms
							.saturating_sub(shadow_wait_before),
					)
				} else {
					Duration::ZERO
				};
			if state.draining && state.queue_slots.available_permits() >= self.queue_capacity {
				state.draining = false;
			}
			if (state.recovering || state.draining)
				&& stale_available
				&& inherited_shadow_decision.is_none()
			{
				// Reactive 429 recovery would queue this request behind the cooldown, so serve
				// stale instead. A Pass decision reserved a virtual token that is not used.
				if shadow_decision == Some(ProactiveShadowDecision::Pass) {
					if let Some(shadow) = state.proactive_shadow.as_mut() {
						shadow.tokens += 1.0;
					}
				}
				state.window.stale_instead_of_cooldown =
					state.window.stale_instead_of_cooldown.saturating_add(1);
				return Ok(HostThrottlePermit {
					waited: Duration::ZERO,
					throttled: false,
					shadow_decision,
					prefer_stale: true,
					_gate: None,
					_deadline_slot: None,
				});
			}
			if !state.recovering && !state.draining && proactive_wait.is_zero() {
				state.window.sends = state.window.sends.saturating_add(1);
				return Ok(HostThrottlePermit {
					waited: Duration::ZERO,
					throttled: false,
					shadow_decision,
					prefer_stale: false,
					_gate: None,
					_deadline_slot: None,
				});
			}
			(
				state.gate.clone(),
				state.queue_slots.clone(),
				state.cooldown_until.saturating_duration_since(now),
				shadow_decision,
				proactive_wait,
			)
		};
		if !proactive_wait.is_zero() {
			let remaining = wait_budget
				.saturating_sub(started.elapsed())
				.min(wait_limit.saturating_sub(started.elapsed()));
			let sleep_for = proactive_wait.min(remaining);
			let proactive_waited = if sleep_for.is_zero() {
				Duration::ZERO
			} else {
				let wait_started = Instant::now();
				tokio::time::sleep(sleep_for).await;
				wait_started.elapsed()
			};
			let result = Box::pin(self.acquire_with_limit(
				url,
				wait_budget.saturating_sub(started.elapsed()),
				wait_limit.saturating_sub(started.elapsed()),
				Some(shadow_decision),
				false,
			))
			.await;
			if !proactive_waited.is_zero() {
				if let Some(state) = self.states.lock().await.get_mut(&host) {
					state.window.wait_ms = state
						.window
						.wait_ms
						.saturating_add(proactive_waited.as_millis() as u64);
					if result.as_ref().map_or(true, |permit| !permit.throttled) {
						state.window.throttled = state.window.throttled.saturating_add(1);
					}
				}
			}
			return result
				.map(|mut permit| {
					permit.waited = permit.waited.saturating_add(proactive_waited);
					permit.throttled |= !proactive_waited.is_zero();
					permit
				})
				.map_err(|mut rejection| {
					rejection.waited = rejection.waited.saturating_add(proactive_waited);
					rejection
				});
		}
		let queue_slots_for_depth = queue_slots.clone();
		let _queue_slot = match queue_slots.try_acquire_owned() {
			Ok(slot) => slot,
			Err(_) => {
				if let Some(permit) = self
					.drain_fail_open(&host, started.elapsed(), shadow_decision)
					.await
				{
					return Ok(permit);
				}
				self.record_rejection(&host, Duration::ZERO).await;
				return Err(HostThrottleRejection {
					waited: Duration::ZERO,
					retry_after: retry_after.max(Duration::from_secs(1)),
					shadow_decision,
				});
			}
		};
		{
			let queue_depth = self.queue_capacity - queue_slots_for_depth.available_permits();
			if let Some(state) = self.states.lock().await.get_mut(&host) {
				state.window.queue_peak = state.window.queue_peak.max(queue_depth);
			}
		}
		let gate_guard = match tokio::time::timeout(max_wait, gate.lock_owned()).await {
			Ok(guard) => guard,
			Err(_) => {
				let waited = started.elapsed();
				if let Some(permit) = self.drain_fail_open(&host, waited, shadow_decision).await {
					return Ok(permit);
				}
				self.record_rejection(&host, waited).await;
				return Err(HostThrottleRejection {
					waited,
					retry_after: Duration::from_secs(1),
					shadow_decision,
				});
			}
		};
		loop {
			let sleep_for = 'decide: {
				let mut states = self.states.lock().await;
				let now = Instant::now();
				let state = self.state_for_host(&mut states, &host, now);
				if !state.recovering && state.draining {
					let refill_seconds = now
						.saturating_duration_since(state.drain_last_refill)
						.as_secs_f64();
					state.drain_tokens = (state.drain_tokens
						+ refill_seconds * self.recovery_drain_rate_per_second)
						.min(self.recovery_drain_burst);
					state.drain_last_refill = now;
					let waited = started.elapsed();
					let token_wait = if state.drain_tokens >= 1.0 {
						Duration::ZERO
					} else {
						Duration::from_secs_f64(
							(1.0 - state.drain_tokens) / self.recovery_drain_rate_per_second,
						)
					};
					// Never turn pacing into a rejection: send once the wait would not fit.
					let fail_open =
						token_wait + HOST_THROTTLE_DRAIN_MARGIN > max_wait.saturating_sub(waited);
					if token_wait.is_zero() || fail_open {
						if token_wait.is_zero() {
							state.drain_tokens -= 1.0;
							state.window.drain_waited = state.window.drain_waited.saturating_add(1);
						} else {
							state.window.drain_fail_open =
								state.window.drain_fail_open.saturating_add(1);
						}
						// Only this request is left in the queue.
						if self.queue_capacity - state.queue_slots.available_permits() <= 1 {
							state.draining = false;
						}
						state.window.sends = state.window.sends.saturating_add(1);
						state.window.throttled = state.window.throttled.saturating_add(1);
						state.window.wait_ms = state
							.window
							.wait_ms
							.saturating_add(waited.as_millis() as u64);
						return Ok(HostThrottlePermit {
							waited,
							throttled: true,
							shadow_decision,
							prefer_stale: false,
							_gate: None,
							_deadline_slot: None,
						});
					}
					break 'decide token_wait;
				}
				if !state.recovering {
					let waited = started.elapsed();
					state.window.sends = state.window.sends.saturating_add(1);
					state.window.throttled = state.window.throttled.saturating_add(1);
					state.window.wait_ms = state
						.window
						.wait_ms
						.saturating_add(waited.as_millis() as u64);
					return Ok(HostThrottlePermit {
						waited,
						throttled: true,
						shadow_decision,
						prefer_stale: false,
						_gate: None,
						_deadline_slot: None,
					});
				}
				let refill_seconds = now
					.saturating_duration_since(state.last_refill)
					.as_secs_f64();
				state.tokens =
					(state.tokens + refill_seconds * state.rate_per_second).min(self.burst);
				state.last_refill = now;
				state.last_seen = now;

				if now >= state.cooldown_until && state.tokens >= 1.0 {
					state.tokens -= 1.0;
					let waited = started.elapsed();
					state.window.sends = state.window.sends.saturating_add(1);
					state.window.throttled = state.window.throttled.saturating_add(1);
					state.window.wait_ms = state
						.window
						.wait_ms
						.saturating_add(waited.as_millis() as u64);
					return Ok(HostThrottlePermit {
						waited,
						throttled: true,
						shadow_decision,
						prefer_stale: false,
						_gate: Some(gate_guard),
						_deadline_slot: None,
					});
				}

				let cooldown_wait = state.cooldown_until.saturating_duration_since(now);
				let token_wait = if state.tokens >= 1.0 {
					Duration::ZERO
				} else {
					Duration::from_secs_f64((1.0 - state.tokens) / state.rate_per_second)
				};
				cooldown_wait.max(token_wait)
			};

			let elapsed = started.elapsed();
			let remaining = max_wait.saturating_sub(elapsed);
			if sleep_for > remaining || remaining.is_zero() {
				self.record_rejection(&host, elapsed).await;
				return Err(HostThrottleRejection {
					waited: elapsed,
					retry_after: sleep_for.max(Duration::from_secs(1)),
					shadow_decision,
				});
			}
			tokio::time::sleep(sleep_for).await;
		}
	}

	async fn observe_response_with_shadow(
		&self,
		url: &reqwest::Url,
		status: reqwest::StatusCode,
		headers: &reqwest::header::HeaderMap,
		was_throttled: bool,
		shadow_decision: Option<ProactiveShadowDecision>,
	) {
		let Some(host) = Self::host_key(url) else {
			return;
		};

		let mut states = self.states.lock().await;
		let now = Instant::now();
		let proactive_config = self.proactive_hosts.get(&host).cloned();
		let state = self.state_for_host(&mut states, &host, now);
		state.last_seen = now;
		if let Some(config) = &proactive_config {
			Self::observe_proactive_shadow_response(
				&host,
				state,
				config,
				status,
				now,
				parse_retry_after(headers).unwrap_or(HOST_THROTTLE_FALLBACK_COOLDOWN),
				shadow_decision,
			);
		}
		if status.is_success() {
			state.window.responses_2xx = state.window.responses_2xx.saturating_add(1);
		} else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
			state.window.responses_429 = state.window.responses_429.saturating_add(1);
		} else {
			state.window.responses_other = state.window.responses_other.saturating_add(1);
		}
		if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
			let starts_new_cooldown = !state.recovering || now >= state.cooldown_until;
			state.recovering = true;
			state.recovery_successes = 0;
			if !starts_new_cooldown {
				return;
			}
			state.consecutive_429 = state.consecutive_429.saturating_add(1);
			state.rate_per_second = (state.rate_per_second * 0.5).max(self.min_rate_per_second);
			state.tokens = 1.0;
			let retry_after = parse_retry_after(headers).unwrap_or_else(|| {
				let shift = state.consecutive_429.saturating_sub(1).min(4);
				let exponential = (HOST_THROTTLE_FALLBACK_COOLDOWN * (1 << shift))
					.min(HOST_THROTTLE_MAX_COOLDOWN);
				let jitter_ms = SystemTime::now()
					.duration_since(SystemTime::UNIX_EPOCH)
					.unwrap_or_default()
					.subsec_millis() as u64;
				exponential + Duration::from_millis(jitter_ms)
			});
			state.cooldown_until = state.cooldown_until.max(now + retry_after);
			let snapshot = RateLimitHeaderSnapshot::from_headers(headers);
			tracing::warn!(
				host,
				cooldown_ms = retry_after.as_millis() as u64,
				rate_per_second = state.rate_per_second,
				consecutive_429 = state.consecutive_429,
				retry_after = snapshot.retry_after.as_deref().unwrap_or(""),
				retry_after_ms = snapshot.retry_after_ms.unwrap_or(0),
				retry_after_valid = snapshot.retry_after_ms.is_some(),
				ratelimit_limit = snapshot.ratelimit_limit.as_deref().unwrap_or(""),
				ratelimit_remaining = snapshot.ratelimit_remaining.as_deref().unwrap_or(""),
				ratelimit_reset = snapshot.ratelimit_reset.as_deref().unwrap_or(""),
				ratelimit_policy = snapshot.ratelimit_policy.as_deref().unwrap_or(""),
				x_ratelimit_limit = snapshot.x_ratelimit_limit.as_deref().unwrap_or(""),
				x_ratelimit_remaining = snapshot.x_ratelimit_remaining.as_deref().unwrap_or(""),
				x_ratelimit_reset = snapshot.x_ratelimit_reset.as_deref().unwrap_or(""),
				server = snapshot.server.as_deref().unwrap_or(""),
				cf_ray = snapshot.cf_ray.as_deref().unwrap_or(""),
				"host throttle cooldown activated"
			);
		} else if status.is_success()
			&& state.recovering
			&& was_throttled
			// A success during the cooldown comes from a request sent before the 429, so it
			// says nothing about whether the host accepts requests again.
			&& now >= state.cooldown_until
		{
			state.consecutive_429 = 0;
			state.recovery_successes = state.recovery_successes.saturating_add(1);
			if state.recovery_successes >= HOST_THROTTLE_RECOVERY_SUCCESSES {
				state.recovering = false;
				state.rate_per_second = self.max_rate_per_second;
				state.tokens = self.burst;
				// Release the queue built up during recovery gradually instead of all at once.
				if self.recovery_drain_rate_per_second > 0.0
					&& state.queue_slots.available_permits() < self.queue_capacity
				{
					state.draining = true;
					state.drain_tokens = self.recovery_drain_burst;
					state.drain_last_refill = now;
				}
			}
		}
	}

	#[cfg(test)]
	async fn observe_response(
		&self,
		url: &reqwest::Url,
		status: reqwest::StatusCode,
		headers: &reqwest::header::HeaderMap,
		was_throttled: bool,
	) {
		let shadow_decision = Self::host_key(url)
			.filter(|host| self.proactive_hosts.contains_key(host))
			.map(|_| ProactiveShadowDecision::Pass);
		self.observe_response_with_shadow(url, status, headers, was_throttled, shadow_decision)
			.await;
	}

	#[cfg(test)]
	async fn rate_for(&self, url: &reqwest::Url) -> Option<f64> {
		let host = Self::host_key(url)?;
		self.states
			.lock()
			.await
			.get(&host)
			.map(|state| state.rate_per_second)
	}

	#[cfg(test)]
	async fn is_recovering(&self, url: &reqwest::Url) -> bool {
		let Some(host) = Self::host_key(url) else {
			return false;
		};
		self.states
			.lock()
			.await
			.get(&host)
			.is_some_and(|state| state.recovering)
	}
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
	let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
	if let Ok(seconds) = value.trim().parse::<u64>() {
		return (seconds > 0).then(|| Duration::from_secs(seconds));
	}
	let retry_at = httpdate::parse_http_date(value).ok()?;
	let duration = retry_at.duration_since(SystemTime::now()).ok()?;
	(!duration.is_zero()).then_some(duration)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RateLimitHeaderSnapshot {
	retry_after: Option<String>,
	retry_after_ms: Option<u64>,
	ratelimit_limit: Option<String>,
	ratelimit_remaining: Option<String>,
	ratelimit_reset: Option<String>,
	ratelimit_policy: Option<String>,
	x_ratelimit_limit: Option<String>,
	x_ratelimit_remaining: Option<String>,
	x_ratelimit_reset: Option<String>,
	server: Option<String>,
	cf_ray: Option<String>,
}

impl RateLimitHeaderSnapshot {
	fn from_headers(headers: &reqwest::header::HeaderMap) -> Self {
		fn value(headers: &reqwest::header::HeaderMap, name: &'static str) -> Option<String> {
			headers
				.get(name)
				.and_then(|value| value.to_str().ok())
				.map(|value| value.chars().take(256).collect())
		}

		Self {
			retry_after: value(headers, "retry-after"),
			retry_after_ms: parse_retry_after(headers)
				.map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64),
			ratelimit_limit: value(headers, "ratelimit-limit"),
			ratelimit_remaining: value(headers, "ratelimit-remaining"),
			ratelimit_reset: value(headers, "ratelimit-reset"),
			ratelimit_policy: value(headers, "ratelimit-policy"),
			x_ratelimit_limit: value(headers, "x-ratelimit-limit"),
			x_ratelimit_remaining: value(headers, "x-ratelimit-remaining"),
			x_ratelimit_reset: value(headers, "x-ratelimit-reset"),
			server: value(headers, "server"),
			cf_ray: value(headers, "cf-ray"),
		}
	}
}

fn log_upstream_429(url: &reqwest::Url, headers: &reqwest::header::HeaderMap) {
	let snapshot = RateLimitHeaderSnapshot::from_headers(headers);
	tracing::warn!(
		target_host = url.host_str().unwrap_or("unknown"),
		retry_after = snapshot.retry_after.as_deref().unwrap_or(""),
		retry_after_ms = snapshot.retry_after_ms.unwrap_or(0),
		retry_after_valid = snapshot.retry_after_ms.is_some(),
		ratelimit_limit = snapshot.ratelimit_limit.as_deref().unwrap_or(""),
		ratelimit_remaining = snapshot.ratelimit_remaining.as_deref().unwrap_or(""),
		ratelimit_reset = snapshot.ratelimit_reset.as_deref().unwrap_or(""),
		ratelimit_policy = snapshot.ratelimit_policy.as_deref().unwrap_or(""),
		x_ratelimit_limit = snapshot.x_ratelimit_limit.as_deref().unwrap_or(""),
		x_ratelimit_remaining = snapshot.x_ratelimit_remaining.as_deref().unwrap_or(""),
		x_ratelimit_reset = snapshot.x_ratelimit_reset.as_deref().unwrap_or(""),
		server = snapshot.server.as_deref().unwrap_or(""),
		cf_ray = snapshot.cf_ray.as_deref().unwrap_or(""),
		"upstream 429 response headers"
	);
}

/// Records the deadline fallback result and decides what to do when it timed out.
/// Returns true when the request should be sent without a send slot (fail-open)
/// instead of answering 503. `already_failed_open` is true when this request was
/// already sent once this way: a second send would land in the same cooldown.
async fn record_deadline_fallback(
	throttle: &HostThrottle,
	url: &reqwest::Url,
	metric_host: &str,
	stats: &GlobalStats,
	context: DeadlineFallbackContext,
	fallback: &Result<HostThrottlePermit, HostThrottleRejection>,
	already_failed_open: bool,
) -> bool {
	if fallback.is_err() && !already_failed_open && throttle.try_fail_open(url).await {
		stats.observe_deadline_fallback_fail_open(metric_host);
		true
	} else {
		stats.observe_deadline_fallback(fallback, context, metric_host);
		false
	}
}

fn throttle_wait_budget(config: &ConfigFile, request_started: Instant) -> Duration {
	let request_timeout = Duration::from_millis(config.timeout);
	let fetch_reserve = Duration::from_millis(config.connect_timeout_ms.min(config.timeout));
	request_timeout
		.saturating_sub(request_started.elapsed())
		.saturating_sub(fetch_reserve)
}

fn throttle_deadline_fallback_budget(config: &ConfigFile, request_started: Instant) -> Duration {
	let request_timeout = Duration::from_millis(config.timeout);
	let fetch_reserve =
		Duration::from_millis(config.connect_timeout_ms.min(config.timeout).div_ceil(2));
	request_timeout
		.saturating_sub(request_started.elapsed())
		.saturating_sub(fetch_reserve)
}

fn response_retry_after(wait: Duration) -> axum::http::HeaderValue {
	let seconds = wait
		.as_secs()
		.saturating_add(u64::from(wait.subsec_nanos() > 0))
		.max(1);
	axum::http::HeaderValue::from_str(&seconds.to_string())
		.unwrap_or_else(|_| axum::http::HeaderValue::from_static("1"))
}

struct OtlpMetrics {
	requests: Counter<u64>,
	errors: Counter<u64>,
	caller_domain_requests: Counter<u64>,
	target_domain_requests: Counter<u64>,
	requests_active: UpDownCounter<i64>,
	upstream_responses: Counter<u64>,
	request_duration: Histogram<f64>,
	url_check_duration: Histogram<f64>,
	download_wait_duration: Histogram<f64>,
	upstream_ttfb_duration: Histogram<f64>,
	upstream_body_duration: Histogram<f64>,
	cpu_wait_duration: Histogram<f64>,
	decode_duration: Histogram<f64>,
	encode_duration: Histogram<f64>,
	cache_requests: Counter<u64>,
	cache_entries: Gauge<u64>,
	cache_bytes: Gauge<u64>,
	cache_capacity_bytes: Gauge<u64>,
	cache_capacity_evictions: Counter<u64>,
	cache_expired_evictions: Counter<u64>,
	source_cache_requests: Counter<u64>,
	source_cache_writes: Counter<u64>,
	source_cache_rescues: Counter<u64>,
	source_cache_disk_read_bytes: Counter<u64>,
	source_cache_disk_write_bytes: Counter<u64>,
	source_cache_expired_removals: Counter<u64>,
	singleflight_active: Gauge<u64>,
	static_requests: Counter<u64>,
	downloads_active: Gauge<u64>,
	downloads_limit: Gauge<u64>,
	cpu_active: Gauge<u64>,
	cpu_limit: Gauge<u64>,
	buffer_used_bytes: Gauge<u64>,
	buffer_limit_bytes: Gauge<u64>,
	buffer_wait_duration: Histogram<f64>,
	outputs: Counter<u64>,
	input_bytes: Counter<u64>,
	output_bytes: Counter<u64>,
	passthrough: Counter<u64>,
	processing_errors: Counter<u64>,
	fetch_errors: Counter<u64>,
	host_throttle_requests: Counter<u64>,
	host_throttle_wait_duration: Histogram<f64>,
	fetch_retry_attempts: Counter<u64>,
	connect_breaker_events: Counter<u64>,
	fetch_retry_successes: Counter<u64>,
	upstream_429_rescue_outcomes: Counter<u64>,
	host_throttle_deadline_fallback_outcomes: Counter<u64>,
	host_throttle_deadline_fallback_terminal_outcomes: Counter<u64>,
	dns_cache_requests: Counter<u64>,
	dns_cache_entries: Gauge<u64>,
	dns_cache_capacity_entries: Gauge<u64>,
	stale_served: Counter<u64>,
	animations: Counter<u64>,
	animation_frames: Counter<u64>,
	animation_input_bytes: Counter<u64>,
	animation_output_bytes: Counter<u64>,
	uptime: Gauge<f64>,
}
impl OtlpMetrics {
	fn new(provider: &SdkMeterProvider) -> Self {
		let meter = provider.meter(env!("CARGO_PKG_NAME"));
		Self {
			requests: meter.u64_counter("media_proxy_requests_total").build(),
			errors: meter.u64_counter("media_proxy_errors_total").build(),
			caller_domain_requests: meter
				.u64_counter("media_proxy_caller_domain_requests_total")
				.build(),
			target_domain_requests: meter
				.u64_counter("media_proxy_target_domain_requests_total")
				.build(),
			requests_active: meter
				.i64_up_down_counter("media_proxy_requests_active")
				.build(),
			upstream_responses: meter
				.u64_counter("media_proxy_upstream_responses_total")
				.build(),
			request_duration: duration_histogram(&meter, "media_proxy_request_duration"),
			url_check_duration: duration_histogram(&meter, "media_proxy_url_check_duration"),
			download_wait_duration: duration_histogram(
				&meter,
				"media_proxy_download_wait_duration",
			),
			upstream_ttfb_duration: duration_histogram(
				&meter,
				"media_proxy_upstream_ttfb_duration",
			),
			upstream_body_duration: duration_histogram(
				&meter,
				"media_proxy_upstream_body_duration",
			),
			cpu_wait_duration: duration_histogram(&meter, "media_proxy_cpu_wait_duration"),
			decode_duration: duration_histogram(&meter, "media_proxy_decode_duration"),
			encode_duration: duration_histogram(&meter, "media_proxy_encode_duration"),
			cache_requests: meter
				.u64_counter("media_proxy_cache_requests_total")
				.build(),
			cache_entries: meter.u64_gauge("media_proxy_cache_entries").build(),
			cache_bytes: meter.u64_gauge("media_proxy_cache_bytes").build(),
			cache_capacity_bytes: meter.u64_gauge("media_proxy_cache_capacity_bytes").build(),
			cache_capacity_evictions: meter
				.u64_counter("media_proxy_cache_capacity_evictions_total")
				.build(),
			cache_expired_evictions: meter
				.u64_counter("media_proxy_cache_expired_evictions_total")
				.build(),
			source_cache_requests: meter
				.u64_counter("media_proxy_source_cache_requests_total")
				.build(),
			source_cache_writes: meter
				.u64_counter("media_proxy_source_cache_writes_total")
				.build(),
			source_cache_rescues: meter
				.u64_counter("media_proxy_source_cache_rescues_total")
				.build(),
			source_cache_disk_read_bytes: meter
				.u64_counter("media_proxy_source_cache_disk_read_bytes_total")
				.build(),
			source_cache_disk_write_bytes: meter
				.u64_counter("media_proxy_source_cache_disk_write_bytes_total")
				.build(),
			source_cache_expired_removals: meter
				.u64_counter("media_proxy_source_cache_expired_removals_total")
				.build(),
			singleflight_active: meter.u64_gauge("media_proxy_singleflight_active").build(),
			static_requests: meter
				.u64_counter("media_proxy_static_requests_total")
				.build(),
			downloads_active: meter.u64_gauge("media_proxy_downloads_active").build(),
			downloads_limit: meter.u64_gauge("media_proxy_downloads_limit").build(),
			cpu_active: meter.u64_gauge("media_proxy_cpu_active").build(),
			cpu_limit: meter.u64_gauge("media_proxy_cpu_limit").build(),
			buffer_used_bytes: meter.u64_gauge("media_proxy_buffer_used_bytes").build(),
			buffer_limit_bytes: meter.u64_gauge("media_proxy_buffer_limit_bytes").build(),
			buffer_wait_duration: duration_histogram(&meter, "media_proxy_buffer_wait_duration"),
			outputs: meter.u64_counter("media_proxy_outputs_total").build(),
			input_bytes: meter.u64_counter("media_proxy_input_bytes_total").build(),
			output_bytes: meter.u64_counter("media_proxy_output_bytes_total").build(),
			passthrough: meter.u64_counter("media_proxy_passthrough_total").build(),
			processing_errors: meter
				.u64_counter("media_proxy_processing_errors_total")
				.build(),
			fetch_errors: meter.u64_counter("media_proxy_fetch_errors_total").build(),
			host_throttle_requests: meter
				.u64_counter("media_proxy_host_throttle_requests_total")
				.build(),
			host_throttle_wait_duration: duration_histogram(
				&meter,
				"media_proxy_host_throttle_wait_duration",
			),
			fetch_retry_attempts: meter
				.u64_counter("media_proxy_fetch_retry_attempts_total")
				.build(),
			connect_breaker_events: meter
				.u64_counter("media_proxy_connect_breaker_events_total")
				.build(),
			fetch_retry_successes: meter
				.u64_counter("media_proxy_fetch_retry_successes_total")
				.build(),
			upstream_429_rescue_outcomes: meter
				.u64_counter("media_proxy_upstream_429_rescue_outcomes_total")
				.build(),
			host_throttle_deadline_fallback_outcomes: meter
				.u64_counter("media_proxy_host_throttle_deadline_fallback_outcomes_total")
				.build(),
			host_throttle_deadline_fallback_terminal_outcomes: meter
				.u64_counter("media_proxy_host_throttle_deadline_fallback_terminal_outcomes_total")
				.build(),
			dns_cache_requests: meter
				.u64_counter("media_proxy_dns_cache_requests_total")
				.build(),
			dns_cache_entries: meter.u64_gauge("media_proxy_dns_cache_entries").build(),
			dns_cache_capacity_entries: meter
				.u64_gauge("media_proxy_dns_cache_capacity_entries")
				.build(),
			stale_served: meter.u64_counter("media_proxy_stale_served_total").build(),
			animations: meter.u64_counter("media_proxy_animations_total").build(),
			animation_frames: meter
				.u64_counter("media_proxy_animation_frames_total")
				.build(),
			animation_input_bytes: meter
				.u64_counter("media_proxy_animation_input_bytes_total")
				.build(),
			animation_output_bytes: meter
				.u64_counter("media_proxy_animation_output_bytes_total")
				.build(),
			uptime: meter.f64_gauge("media_proxy_uptime").with_unit("s").build(),
		}
	}

	fn record_completion(&self, status: u16, has_error: bool, total_duration: Duration) {
		let final_status_class = KeyValue::new("status_class", status_class(status));
		self.requests
			.add(1, std::slice::from_ref(&final_status_class));
		if status >= 400 || has_error {
			self.errors
				.add(1, std::slice::from_ref(&final_status_class));
		}
		self.request_duration
			.record(total_duration.as_secs_f64(), &[]);
	}

	fn record_domains(&self, caller_domain: &str, target_domain: &str, is_error: bool) {
		self.caller_domain_requests.add(
			1,
			&[
				KeyValue::new("caller_domain", caller_domain.to_owned()),
				KeyValue::new("error", is_error),
			],
		);
		self.target_domain_requests.add(
			1,
			&[
				KeyValue::new("target_domain", target_domain.to_owned()),
				KeyValue::new("error", is_error),
			],
		);
	}

	fn record_phases(&self, timings: &PhaseTimings, is_static_path: bool) {
		if let Some(dns_hit) = timings.dns_hit {
			self.dns_cache_requests
				.add(1, &[KeyValue::new("result", dns_hit.to_string())]);
		}
		if let Some(cache_result) = timings.cache_result {
			let attributes = [KeyValue::new("result", cache_result.to_string())];
			self.cache_requests.add(1, &attributes);
			if is_static_path {
				self.static_requests.add(1, &attributes);
			}
		}
		if let Some(upstream_status) = timings.upstream_status {
			self.upstream_responses.add(
				1,
				&[KeyValue::new("status_class", status_class(upstream_status))],
			);
		}
		self.url_check_duration
			.record(timings.check.as_secs_f64(), &[]);
		self.download_wait_duration
			.record(timings.dl_wait.as_secs_f64(), &[]);
		self.upstream_ttfb_duration
			.record(timings.ttfb.as_secs_f64(), &[]);
		self.upstream_body_duration
			.record(timings.body.as_secs_f64(), &[]);
		self.cpu_wait_duration
			.record(timings.cpu_wait.as_secs_f64(), &[]);
		self.buffer_wait_duration
			.record(timings.buffer_wait.as_secs_f64(), &[]);
		self.decode_duration
			.record(timings.decode.as_secs_f64(), &[]);
		self.encode_duration
			.record(timings.encode.as_secs_f64(), &[]);
	}

	fn record_outcome(
		&self,
		timings: &PhaseTimings,
		status: u16,
		has_error: bool,
		error_detail: Option<&str>,
	) {
		if timings.passthrough {
			self.passthrough.add(1, &[]);
		}
		if matches!(timings.cache_result, Some(CacheResult::Stale)) {
			self.stale_served.add(1, &[]);
		}
		if let Some(fetch_error) = timings.fetch_err.as_deref() {
			self.fetch_errors.add(
				1,
				&[KeyValue::new("category", fetch_error_category(fetch_error))],
			);
		} else if status >= 400 || has_error {
			if let Some(category) = proxy_error_category(error_detail) {
				self.processing_errors
					.add(1, &[KeyValue::new("category", category)]);
			}
		}
		if timings.fetch_retry_succeeded {
			self.fetch_retry_successes.add(1, &[]);
		}
		if timings.anim {
			self.animations.add(1, &[]);
			self.animation_frames.add(timings.anim_frames as u64, &[]);
			self.animation_input_bytes
				.add(timings.anim_in_bytes as u64, &[]);
			self.animation_output_bytes
				.add(timings.anim_out_bytes as u64, &[]);
		}
	}

	fn record_processed_output(
		&self,
		content_type: Option<&str>,
		input_bytes: usize,
		output_bytes: usize,
	) {
		self.outputs
			.add(1, &[KeyValue::new("format", output_format(content_type))]);
		self.input_bytes.add(input_bytes as u64, &[]);
		self.output_bytes.add(output_bytes as u64, &[]);
	}

	fn record_resource_snapshot(
		&self,
		snapshot: ResourceSnapshot,
		eviction_deltas: (u64, u64),
		source_cache_deltas: (u64, u64, u64),
	) {
		self.cache_entries.record(snapshot.cache_entries, &[]);
		self.cache_bytes.record(snapshot.cache_bytes, &[]);
		self.cache_capacity_bytes
			.record(snapshot.cache_capacity_bytes, &[]);
		self.cache_capacity_evictions.add(eviction_deltas.0, &[]);
		self.cache_expired_evictions.add(eviction_deltas.1, &[]);
		self.source_cache_disk_read_bytes
			.add(source_cache_deltas.0, &[]);
		self.source_cache_disk_write_bytes
			.add(source_cache_deltas.1, &[]);
		self.source_cache_expired_removals
			.add(source_cache_deltas.2, &[]);
		self.singleflight_active
			.record(snapshot.singleflight_active, &[]);
		self.downloads_active.record(snapshot.downloads_active, &[]);
		self.downloads_limit.record(snapshot.downloads_limit, &[]);
		self.cpu_active.record(snapshot.cpu_active, &[]);
		self.cpu_limit.record(snapshot.cpu_limit, &[]);
		self.buffer_used_bytes
			.record(snapshot.buffer_used_bytes, &[]);
		self.buffer_limit_bytes
			.record(snapshot.buffer_limit_bytes, &[]);
		self.dns_cache_entries
			.record(snapshot.dns_cache_entries, &[]);
		self.dns_cache_capacity_entries
			.record(snapshot.dns_cache_capacity_entries, &[]);
		self.uptime.record(snapshot.uptime_seconds, &[]);
	}
}

fn output_format(content_type: Option<&str>) -> &'static str {
	match content_type
		.unwrap_or_default()
		.split(';')
		.next()
		.unwrap_or_default()
		.trim()
	{
		"image/jpeg" => "jpeg",
		"image/png" => "png",
		"image/webp" => "webp",
		"image/avif" => "avif",
		_ => "other",
	}
}

struct ResourceSnapshot {
	cache_entries: u64,
	cache_bytes: u64,
	cache_capacity_bytes: u64,
	singleflight_active: u64,
	downloads_active: u64,
	downloads_limit: u64,
	cpu_active: u64,
	cpu_limit: u64,
	buffer_used_bytes: u64,
	buffer_limit_bytes: u64,
	dns_cache_entries: u64,
	dns_cache_capacity_entries: u64,
	uptime_seconds: f64,
}

fn record_resource_metrics(
	metrics: &OtlpMetrics,
	response_cache: &ResponseCache,
	dns_cache: &DnsCache,
	download_semaphore: &Semaphore,
	download_limit: usize,
	cpu_semaphore: &Semaphore,
	cpu_limit: usize,
	buffer_budget: &Semaphore,
	buffer_limit: usize,
	cache_capacity_bytes: u64,
	source_cache: Option<&source_cache::SourceCache>,
	process_started: Instant,
	previous_evictions: &mut (u64, u64),
	previous_source_cache_stats: &mut source_cache::SourceCacheStats,
) {
	let (cache_entries, cache_bytes) = response_cache.stats();
	let cumulative_evictions = response_cache.cumulative_evictions();
	let eviction_deltas = (
		cumulative_evictions.0.saturating_sub(previous_evictions.0),
		cumulative_evictions.1.saturating_sub(previous_evictions.1),
	);
	*previous_evictions = cumulative_evictions;
	let source_cache_stats = source_cache.map(|cache| cache.stats()).unwrap_or_default();
	let source_cache_deltas = (
		source_cache_stats
			.disk_read_bytes
			.saturating_sub(previous_source_cache_stats.disk_read_bytes),
		source_cache_stats
			.disk_write_bytes
			.saturating_sub(previous_source_cache_stats.disk_write_bytes),
		source_cache_stats
			.expired_removals
			.saturating_sub(previous_source_cache_stats.expired_removals),
	);
	*previous_source_cache_stats = source_cache_stats;
	metrics.record_resource_snapshot(
		ResourceSnapshot {
			cache_entries: cache_entries as u64,
			cache_bytes: cache_bytes as u64,
			cache_capacity_bytes,
			singleflight_active: response_cache.inflight_count() as u64,
			downloads_active: download_limit.saturating_sub(download_semaphore.available_permits())
				as u64,
			downloads_limit: download_limit as u64,
			cpu_active: cpu_limit.saturating_sub(cpu_semaphore.available_permits()) as u64,
			cpu_limit: cpu_limit as u64,
			buffer_used_bytes: buffer_limit.saturating_sub(buffer_budget.available_permits())
				as u64,
			buffer_limit_bytes: buffer_limit as u64,
			dns_cache_entries: dns_cache.len() as u64,
			dns_cache_capacity_entries: dns_cache.max_entries as u64,
			uptime_seconds: process_started.elapsed().as_secs_f64(),
		},
		eviction_deltas,
		source_cache_deltas,
	);
}

const DURATION_HISTOGRAM_BOUNDARIES: &[f64] = &[
	0.0, 0.001, 0.002, 0.003, 0.004, 0.005, 0.006, 0.007, 0.008, 0.009, 0.01, 0.02, 0.03, 0.04,
	0.05, 0.06, 0.07, 0.08, 0.09, 0.1, 0.15, 0.2, 0.25, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0,
	1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 12.5, 15.0, 20.0, 25.0, 35.0,
	50.0, 75.0, 100.0, 150.0, 250.0,
];

fn duration_histogram(meter: &opentelemetry::metrics::Meter, name: &'static str) -> Histogram<f64> {
	meter
		.f64_histogram(name)
		.with_unit("s")
		.with_boundaries(DURATION_HISTOGRAM_BOUNDARIES.to_vec())
		.build()
}

fn status_class(status: u16) -> &'static str {
	match status {
		100..=199 => "1xx",
		200..=299 => "2xx",
		300..=399 => "3xx",
		400..=499 => "4xx",
		500..=599 => "5xx",
		_ => "other",
	}
}

fn proxy_error_category(detail: Option<&str>) -> Option<&'static str> {
	let detail = detail.unwrap_or_default().to_ascii_lowercase();
	if detail.starts_with("status:") {
		None
	} else if detail.contains("decode") || detail.contains("unknown format") {
		Some("decode")
	} else if detail.contains("encode") || detail.contains("cpusemaphore") {
		Some("encode")
	} else if detail.contains("length") || detail.contains("bufferbudget") {
		Some("size")
	} else if detail.contains("blocked")
		|| detail.contains("private")
		|| detail.contains("loopback")
		|| detail.starts_with("scheme:")
		|| detail == "no host"
		|| detail == "no port"
		|| detail.contains("relativeurlwithoutbase")
		|| detail.contains("emptyhost")
		|| detail.contains("invalidport")
		|| detail.contains("invalidipv")
		|| detail.contains("idna")
	{
		Some("policy")
	} else {
		Some("internal")
	}
}

fn fetch_error_category(detail: &str) -> &'static str {
	match detail.split(':').next().unwrap_or("other") {
		"dns" => "dns",
		"connect" => "connect",
		"timeout" => "timeout",
		"reset" => "reset",
		"body" => "body",
		"throttle" => "throttle",
		"breaker" => "breaker",
		_ => "other",
	}
}

/// 定期統計ログ用のグローバルカウンタ。
/// emit_summary でインクリメントし、60秒ごとにリセット＋ログ出力する。
struct GlobalStats {
	otlp: Option<Arc<OtlpMetrics>>,
	requests: AtomicU64,
	errors: AtomicU64,
	cache_hits: AtomicU64,
	cache_misses: AtomicU64,
	cache_evicted_reaccesses: AtomicU64,
	ferr_connect: AtomicU64,
	ferr_timeout: AtomicU64,
	ferr_dns: AtomicU64,
	ferr_reset: AtomicU64,
	ferr_body: AtomicU64,
	ferr_throttle: AtomicU64,
	ferr_other: AtomicU64,
	ferr_breaker: AtomicU64,
	throttle_passed: AtomicU64,
	throttle_waited: AtomicU64,
	throttle_rejected: AtomicU64,
	throttle_wait_ms: AtomicU64,
	throttle_wait_max_ms: AtomicU64,
	retry_attempts: AtomicU64,
	retry_saved: AtomicU64,
	upstream_429_rescue_attempts: AtomicU64,
	upstream_429_retry_saved: AtomicU64,
	upstream_429_stale_saved: AtomicU64,
	upstream_429_unrescued: AtomicU64,
	throttle_deadline_fallback_attempts: AtomicU64,
	throttle_deadline_fallback_acquired: AtomicU64,
	throttle_initial_wait_timeouts: AtomicU64,
	throttle_429_retry_wait_timeouts: AtomicU64,
	throttle_connect_retry_wait_timeouts: AtomicU64,
	throttle_wait_fail_open: AtomicU64,
	throttle_deadline_fallback_response_2xx: AtomicU64,
	throttle_deadline_fallback_response_429: AtomicU64,
	throttle_deadline_fallback_response_other: AtomicU64,
	throttle_deadline_fallback_connect_timeout: AtomicU64,
	throttle_deadline_fallback_body_error: AtomicU64,
	throttle_deadline_fallback_request_deadline_exceeded: AtomicU64,
	http1_responses: AtomicU64,
	http2_responses: AtomicU64,
	cache_stale_served: AtomicU64,
	upstream_2xx: AtomicU64,
	upstream_3xx: AtomicU64,
	upstream_404: AtomicU64,
	upstream_410: AtomicU64,
	upstream_429: AtomicU64,
	upstream_other_4xx: AtomicU64,
	upstream_5xx: AtomicU64,
	dl_wait_ms: AtomicU64,
	dl_wait_max_ms: AtomicU64,
	cpu_wait_ms: AtomicU64,
	cpu_wait_max_ms: AtomicU64,
	ttfb_max_ms: AtomicU64,
	body_max_ms: AtomicU64,
	decode_max_ms: AtomicU64,
	encode_max_ms: AtomicU64,
	dl_active_max: AtomicU64,
	cpu_active_max: AtomicU64,
	buf_used_max_bytes: AtomicU64,
	perr_upstream_status: AtomicU64,
	decode_error: AtomicU64,
	encode_error: AtomicU64,
	size_reject: AtomicU64,
	policy_reject: AtomicU64,
	internal_error: AtomicU64,
	passthrough_requests: AtomicU64,
	output_jpeg: AtomicU64,
	output_png: AtomicU64,
	output_webp: AtomicU64,
	output_avif: AtomicU64,
	output_other: AtomicU64,
	processed_input_bytes: AtomicU64,
	processed_output_bytes: AtomicU64,
	static_requests: AtomicU64,
	static_hits: AtomicU64,
	static_misses: AtomicU64,
	static_joined: AtomicU64,
	static_cache_insertions: AtomicU64,
	static_output_bytes: AtomicU64,
}
impl GlobalStats {
	fn new() -> Self {
		Self {
			otlp: None,
			requests: AtomicU64::new(0),
			errors: AtomicU64::new(0),
			cache_hits: AtomicU64::new(0),
			cache_misses: AtomicU64::new(0),
			cache_evicted_reaccesses: AtomicU64::new(0),
			ferr_connect: AtomicU64::new(0),
			ferr_timeout: AtomicU64::new(0),
			ferr_dns: AtomicU64::new(0),
			ferr_reset: AtomicU64::new(0),
			ferr_body: AtomicU64::new(0),
			ferr_throttle: AtomicU64::new(0),
			ferr_other: AtomicU64::new(0),
			ferr_breaker: AtomicU64::new(0),
			throttle_passed: AtomicU64::new(0),
			throttle_waited: AtomicU64::new(0),
			throttle_rejected: AtomicU64::new(0),
			throttle_wait_ms: AtomicU64::new(0),
			throttle_wait_max_ms: AtomicU64::new(0),
			retry_attempts: AtomicU64::new(0),
			retry_saved: AtomicU64::new(0),
			upstream_429_rescue_attempts: AtomicU64::new(0),
			upstream_429_retry_saved: AtomicU64::new(0),
			upstream_429_stale_saved: AtomicU64::new(0),
			upstream_429_unrescued: AtomicU64::new(0),
			throttle_deadline_fallback_attempts: AtomicU64::new(0),
			throttle_deadline_fallback_acquired: AtomicU64::new(0),
			throttle_initial_wait_timeouts: AtomicU64::new(0),
			throttle_429_retry_wait_timeouts: AtomicU64::new(0),
			throttle_connect_retry_wait_timeouts: AtomicU64::new(0),
			throttle_wait_fail_open: AtomicU64::new(0),
			throttle_deadline_fallback_response_2xx: AtomicU64::new(0),
			throttle_deadline_fallback_response_429: AtomicU64::new(0),
			throttle_deadline_fallback_response_other: AtomicU64::new(0),
			throttle_deadline_fallback_connect_timeout: AtomicU64::new(0),
			throttle_deadline_fallback_body_error: AtomicU64::new(0),
			throttle_deadline_fallback_request_deadline_exceeded: AtomicU64::new(0),
			http1_responses: AtomicU64::new(0),
			http2_responses: AtomicU64::new(0),
			cache_stale_served: AtomicU64::new(0),
			upstream_2xx: AtomicU64::new(0),
			upstream_3xx: AtomicU64::new(0),
			upstream_404: AtomicU64::new(0),
			upstream_410: AtomicU64::new(0),
			upstream_429: AtomicU64::new(0),
			upstream_other_4xx: AtomicU64::new(0),
			upstream_5xx: AtomicU64::new(0),
			dl_wait_ms: AtomicU64::new(0),
			dl_wait_max_ms: AtomicU64::new(0),
			cpu_wait_ms: AtomicU64::new(0),
			cpu_wait_max_ms: AtomicU64::new(0),
			ttfb_max_ms: AtomicU64::new(0),
			body_max_ms: AtomicU64::new(0),
			decode_max_ms: AtomicU64::new(0),
			encode_max_ms: AtomicU64::new(0),
			dl_active_max: AtomicU64::new(0),
			cpu_active_max: AtomicU64::new(0),
			buf_used_max_bytes: AtomicU64::new(0),
			perr_upstream_status: AtomicU64::new(0),
			decode_error: AtomicU64::new(0),
			encode_error: AtomicU64::new(0),
			size_reject: AtomicU64::new(0),
			policy_reject: AtomicU64::new(0),
			internal_error: AtomicU64::new(0),
			passthrough_requests: AtomicU64::new(0),
			output_jpeg: AtomicU64::new(0),
			output_png: AtomicU64::new(0),
			output_webp: AtomicU64::new(0),
			output_avif: AtomicU64::new(0),
			output_other: AtomicU64::new(0),
			processed_input_bytes: AtomicU64::new(0),
			processed_output_bytes: AtomicU64::new(0),
			static_requests: AtomicU64::new(0),
			static_hits: AtomicU64::new(0),
			static_misses: AtomicU64::new(0),
			static_joined: AtomicU64::new(0),
			static_cache_insertions: AtomicU64::new(0),
			static_output_bytes: AtomicU64::new(0),
		}
	}
	fn with_otlp(provider: Option<&SdkMeterProvider>) -> Self {
		let mut stats = Self::new();
		stats.otlp = provider.map(|provider| Arc::new(OtlpMetrics::new(provider)));
		stats
	}
	/// カウンタをリセットし、リセット前の値を返す。
	fn swap_reset(&self) -> (u64, u64, u64, u64) {
		(
			self.requests.swap(0, Ordering::Relaxed),
			self.errors.swap(0, Ordering::Relaxed),
			self.cache_hits.swap(0, Ordering::Relaxed),
			self.cache_misses.swap(0, Ordering::Relaxed),
		)
	}
	/// fetch_err カウンタをリセットし値を返す。
	fn swap_reset_ferr(&self) -> (u64, u64, u64, u64, u64, u64, u64, u64) {
		(
			self.ferr_connect.swap(0, Ordering::Relaxed),
			self.ferr_timeout.swap(0, Ordering::Relaxed),
			self.ferr_dns.swap(0, Ordering::Relaxed),
			self.ferr_reset.swap(0, Ordering::Relaxed),
			self.ferr_body.swap(0, Ordering::Relaxed),
			self.ferr_throttle.swap(0, Ordering::Relaxed),
			self.ferr_other.swap(0, Ordering::Relaxed),
			self.ferr_breaker.swap(0, Ordering::Relaxed),
		)
	}
	/// retry カウンタをリセットし値を返す。
	fn swap_reset_retry(&self) -> (u64, u64) {
		(
			self.retry_attempts.swap(0, Ordering::Relaxed),
			self.retry_saved.swap(0, Ordering::Relaxed),
		)
	}
	/// HTTP バージョンカウンタをリセットし値を返す。
	fn swap_reset_http(&self) -> (u64, u64) {
		(
			self.http1_responses.swap(0, Ordering::Relaxed),
			self.http2_responses.swap(0, Ordering::Relaxed),
		)
	}
	/// fetch_err 分類に応じたカウンタをインクリメントする。
	fn inc_ferr(&self, cat: &str) {
		match cat {
			"connect" => {
				self.ferr_connect.fetch_add(1, Ordering::Relaxed);
			}
			"timeout" => {
				self.ferr_timeout.fetch_add(1, Ordering::Relaxed);
			}
			"dns" => {
				self.ferr_dns.fetch_add(1, Ordering::Relaxed);
			}
			"reset" => {
				self.ferr_reset.fetch_add(1, Ordering::Relaxed);
			}
			"body" => {
				self.ferr_body.fetch_add(1, Ordering::Relaxed);
			}
			"throttle" => {
				self.ferr_throttle.fetch_add(1, Ordering::Relaxed);
			}
			"breaker" => {
				self.ferr_breaker.fetch_add(1, Ordering::Relaxed);
			}
			_ => {
				self.ferr_other.fetch_add(1, Ordering::Relaxed);
			}
		}
	}
	fn observe_host_throttle(
		&self,
		result: &Result<HostThrottlePermit, HostThrottleRejection>,
		host: &str,
	) {
		if result.as_ref().is_ok_and(|permit| permit.prefer_stale) {
			return;
		}
		let (outcome, wait) = match result {
			Ok(permit) if !permit.throttled => {
				self.throttle_passed.fetch_add(1, Ordering::Relaxed);
				("passed", permit.waited)
			}
			Ok(permit) => {
				self.throttle_waited.fetch_add(1, Ordering::Relaxed);
				("waited", permit.waited)
			}
			Err(rejection) => {
				self.throttle_rejected.fetch_add(1, Ordering::Relaxed);
				("rejected", rejection.waited)
			}
		};
		let wait_ms = wait.as_millis() as u64;
		self.throttle_wait_ms.fetch_add(wait_ms, Ordering::Relaxed);
		self.throttle_wait_max_ms
			.fetch_max(wait_ms, Ordering::Relaxed);
		if let Some(metrics) = &self.otlp {
			let attributes = [
				KeyValue::new("result", outcome),
				KeyValue::new("host", host.to_owned()),
			];
			metrics.host_throttle_requests.add(1, &attributes);
			metrics
				.host_throttle_wait_duration
				.record(wait.as_secs_f64(), &attributes);
		}
	}
	fn observe_connect_breaker(&self, event: &'static str) {
		if let Some(metrics) = &self.otlp {
			metrics
				.connect_breaker_events
				.add(1, &[KeyValue::new("event", event)]);
		}
	}
	fn start_upstream_429_rescue(&self) {
		self.upstream_429_rescue_attempts
			.fetch_add(1, Ordering::Relaxed);
	}
	fn complete_upstream_429_rescue(&self, result: &'static str, host: &str) {
		let counter = match result {
			"retry_success" => &self.upstream_429_retry_saved,
			"stale" => &self.upstream_429_stale_saved,
			_ => &self.upstream_429_unrescued,
		};
		counter.fetch_add(1, Ordering::Relaxed);
		if let Some(metrics) = &self.otlp {
			metrics.upstream_429_rescue_outcomes.add(
				1,
				&[
					KeyValue::new("result", result),
					KeyValue::new("host", host.to_owned()),
				],
			);
		}
	}
	fn record_source_cache_request(&self, result: &'static str) {
		if let Some(metrics) = &self.otlp {
			metrics
				.source_cache_requests
				.add(1, &[KeyValue::new("result", result)]);
		}
	}
	fn record_source_cache_write(&self, accepted: bool) {
		if let Some(metrics) = &self.otlp {
			metrics.source_cache_writes.add(
				1,
				&[KeyValue::new(
					"result",
					if accepted { "accepted" } else { "rejected" },
				)],
			);
		}
	}
	fn record_source_cache_rescue(&self, reason: &'static str, served: bool) {
		if let Some(metrics) = &self.otlp {
			metrics.source_cache_rescues.add(
				1,
				&[
					KeyValue::new("reason", reason),
					KeyValue::new("result", if served { "served" } else { "failed" }),
				],
			);
		}
	}

	fn observe_deadline_fallback<T>(
		&self,
		result: &Result<T, HostThrottleRejection>,
		context: DeadlineFallbackContext,
		host: &str,
	) {
		self.throttle_deadline_fallback_attempts
			.fetch_add(1, Ordering::Relaxed);
		let outcome = if result.is_ok() {
			self.throttle_deadline_fallback_acquired
				.fetch_add(1, Ordering::Relaxed);
			"acquired"
		} else {
			match context {
				DeadlineFallbackContext::Initial => &self.throttle_initial_wait_timeouts,
				DeadlineFallbackContext::Upstream429Retry => &self.throttle_429_retry_wait_timeouts,
				DeadlineFallbackContext::ConnectRetry => &self.throttle_connect_retry_wait_timeouts,
			}
			.fetch_add(1, Ordering::Relaxed);
			context.timeout_result()
		};
		if let Some(metrics) = &self.otlp {
			metrics.host_throttle_deadline_fallback_outcomes.add(
				1,
				&[
					KeyValue::new("result", outcome),
					KeyValue::new("host", host.to_owned()),
				],
			);
		}
	}
	/// A request whose wait budget ran out is sent anyway instead of answering 503.
	fn observe_deadline_fallback_fail_open(&self, host: &str) {
		self.throttle_deadline_fallback_attempts
			.fetch_add(1, Ordering::Relaxed);
		self.throttle_wait_fail_open.fetch_add(1, Ordering::Relaxed);
		if let Some(metrics) = &self.otlp {
			metrics.host_throttle_deadline_fallback_outcomes.add(
				1,
				&[
					KeyValue::new("result", "fail_open"),
					KeyValue::new("host", host.to_owned()),
				],
			);
		}
	}
	fn observe_deadline_fallback_terminal(&self, result: &'static str) {
		let counter = match result {
			"response_2xx" => &self.throttle_deadline_fallback_response_2xx,
			"response_429" => &self.throttle_deadline_fallback_response_429,
			"connect_timeout" => &self.throttle_deadline_fallback_connect_timeout,
			"body_error" => &self.throttle_deadline_fallback_body_error,
			"request_deadline_exceeded" => {
				&self.throttle_deadline_fallback_request_deadline_exceeded
			}
			_ => &self.throttle_deadline_fallback_response_other,
		};
		counter.fetch_add(1, Ordering::Relaxed);
		if let Some(metrics) = &self.otlp {
			metrics
				.host_throttle_deadline_fallback_terminal_outcomes
				.add(1, &[KeyValue::new("result", result)]);
		}
	}
	fn observe_request(&self, timings: &PhaseTimings, is_static_path: bool) {
		if matches!(timings.cache_result, Some(CacheResult::Evicted)) {
			self.cache_evicted_reaccesses
				.fetch_add(1, Ordering::Relaxed);
		}
		let dl_wait_ms = timings.dl_wait.as_millis() as u64;
		let cpu_wait_ms = timings.cpu_wait.as_millis() as u64;
		self.dl_wait_ms.fetch_add(dl_wait_ms, Ordering::Relaxed);
		self.dl_wait_max_ms.fetch_max(dl_wait_ms, Ordering::Relaxed);
		self.cpu_wait_ms.fetch_add(cpu_wait_ms, Ordering::Relaxed);
		self.cpu_wait_max_ms
			.fetch_max(cpu_wait_ms, Ordering::Relaxed);
		self.ttfb_max_ms
			.fetch_max(timings.ttfb.as_millis() as u64, Ordering::Relaxed);
		self.body_max_ms
			.fetch_max(timings.body.as_millis() as u64, Ordering::Relaxed);
		self.decode_max_ms
			.fetch_max(timings.decode.as_millis() as u64, Ordering::Relaxed);
		self.encode_max_ms
			.fetch_max(timings.encode.as_millis() as u64, Ordering::Relaxed);
		if timings.passthrough {
			self.passthrough_requests.fetch_add(1, Ordering::Relaxed);
		}
		if is_static_path {
			self.static_requests.fetch_add(1, Ordering::Relaxed);
			match timings.cache_result {
				Some(CacheResult::Hit) => {
					self.static_hits.fetch_add(1, Ordering::Relaxed);
				}
				Some(CacheResult::Miss | CacheResult::Evicted) => {
					self.static_misses.fetch_add(1, Ordering::Relaxed);
				}
				Some(CacheResult::Joined) => {
					self.static_joined.fetch_add(1, Ordering::Relaxed);
				}
				_ => {}
			}
		}
		if let Some(status) = timings.upstream_status {
			match status {
				200..=299 => &self.upstream_2xx,
				300..=399 => &self.upstream_3xx,
				404 => &self.upstream_404,
				410 => &self.upstream_410,
				429 => &self.upstream_429,
				400..=499 => &self.upstream_other_4xx,
				500..=599 => &self.upstream_5xx,
				_ => return,
			}
			.fetch_add(1, Ordering::Relaxed);
		}
	}
	fn observe_dl_active(&self, active: usize) {
		self.dl_active_max
			.fetch_max(active as u64, Ordering::Relaxed);
	}
	fn observe_cpu_active(&self, active: usize) {
		self.cpu_active_max
			.fetch_max(active as u64, Ordering::Relaxed);
	}
	fn observe_buf_used(&self, bytes: usize) {
		self.buf_used_max_bytes
			.fetch_max(bytes as u64, Ordering::Relaxed);
	}
	fn inc_proxy_error(&self, timings: &PhaseTimings, detail: Option<&str>) {
		if timings.fetch_err.is_some() {
			return;
		}
		if detail
			.unwrap_or_default()
			.to_ascii_lowercase()
			.starts_with("status:")
		{
			self.perr_upstream_status.fetch_add(1, Ordering::Relaxed);
			return;
		}
		let counter = match proxy_error_category(detail) {
			Some("decode") => &self.decode_error,
			Some("encode") => &self.encode_error,
			Some("size") => &self.size_reject,
			Some("policy") => &self.policy_reject,
			_ => &self.internal_error,
		};
		counter.fetch_add(1, Ordering::Relaxed);
	}
	fn record_processed_output(
		&self,
		content_type: Option<&str>,
		input_bytes: usize,
		output_bytes: usize,
	) {
		if let Some(metrics) = &self.otlp {
			metrics.record_processed_output(content_type, input_bytes, output_bytes);
		}
		let counter = match content_type
			.unwrap_or_default()
			.split(';')
			.next()
			.unwrap_or_default()
			.trim()
		{
			"image/jpeg" => &self.output_jpeg,
			"image/png" => &self.output_png,
			"image/webp" => &self.output_webp,
			"image/avif" => &self.output_avif,
			_ => &self.output_other,
		};
		counter.fetch_add(1, Ordering::Relaxed);
		self.processed_input_bytes
			.fetch_add(input_bytes as u64, Ordering::Relaxed);
		self.processed_output_bytes
			.fetch_add(output_bytes as u64, Ordering::Relaxed);
	}
	fn record_static_insertion(&self, output_bytes: usize) {
		self.static_cache_insertions.fetch_add(1, Ordering::Relaxed);
		self.static_output_bytes
			.fetch_add(output_bytes as u64, Ordering::Relaxed);
	}
}

struct Upstream429RescueGuard {
	stats: Arc<GlobalStats>,
	pending: bool,
	host: String,
}

impl Upstream429RescueGuard {
	fn new(stats: Arc<GlobalStats>) -> Self {
		Self {
			stats,
			pending: false,
			host: METRIC_HOST_OTHER.to_owned(),
		}
	}

	fn start(&mut self, host: String) {
		if !self.pending {
			self.pending = true;
			self.stats.start_upstream_429_rescue();
			self.host = host;
		}
	}

	fn complete(&mut self, result: &'static str) {
		if self.pending {
			self.pending = false;
			self.stats.complete_upstream_429_rescue(result, &self.host);
		}
	}
}

impl Drop for Upstream429RescueGuard {
	fn drop(&mut self) {
		if self.pending {
			self.stats
				.complete_upstream_429_rescue("unrescued", &self.host);
		}
	}
}

type AppState = (
	reqwest::Client,
	Arc<ConfigFile>,
	Arc<Vec<u8>>,
	Arc<resvg::usvg::fontdb::Database>,
	Arc<Semaphore>,
	Arc<NetworkPolicy>,
	Arc<DnsCache>,
	Arc<ResponseCache>,
	Arc<Semaphore>,
	Arc<Semaphore>,
	Arc<GlobalStats>,
	Option<Arc<HostThrottle>>,
	Arc<cache::NegativeCache>,
	Option<Arc<source_cache::SourceCache>>,
	Option<Arc<connect_breaker::ConnectBreaker>>,
);

#[derive(Debug, Serialize, Deserialize)]
pub struct ConfigFile {
	bind_addr: String,
	timeout: u64,
	user_agent: String,
	max_size: u64,
	proxy: Option<String>,
	filter_type: FilterType,
	max_pixels: u32,
	append_headers: Vec<String>,
	load_system_fonts: bool,
	webp_quality: f32,
	encode_avif: bool,
	allowed_networks: Option<Vec<String>>,
	blocked_networks: Option<Vec<String>>,
	blocked_hosts: Option<Vec<String>>,
	/// Octal permission bits for a Unix-domain `bind_addr`, e.g. "0660".
	#[serde(default)]
	unix_socket_permissions: Option<String>,
	/// 正常完了かつ全フェーズ合計がこのms未満のリクエストは、
	/// アクセスログを INFO ではなく DEBUG に落とす(ヘルスチェック等でログが埋まるのを防ぐ)。
	#[serde(default = "default_slow_log_ms")]
	slow_log_ms: u64,
	#[serde(default = "default_true")]
	enable_cache: bool,
	/// キャッシュ合計バイト数上限(既定128MB)。
	#[serde(default = "default_cache_max_bytes")]
	cache_max_bytes: u64,
	/// 1エントリのバイト数上限(既定5MB)。超過するレスポンスはキャッシュしない。
	#[serde(default = "default_cache_entry_max_bytes")]
	cache_entry_max_bytes: u64,
	/// キャッシュTTL(秒、既定3600)。
	#[serde(default = "default_cache_ttl_secs")]
	cache_ttl_secs: u64,
	/// 上流404のネガティブキャッシュTTL(秒、既定3600)。0で無効。
	#[serde(default = "default_negative_cache_404_ttl_secs")]
	negative_cache_404_ttl_secs: u64,
	/// 上流410のネガティブキャッシュTTL(秒、既定86400)。0で無効。
	#[serde(default = "default_negative_cache_410_ttl_secs")]
	negative_cache_410_ttl_secs: u64,
	/// 上流404/410ネガティブキャッシュの最大URL数(既定16384)。
	#[serde(default = "default_negative_cache_max_entries")]
	negative_cache_max_entries: usize,
	/// パススルー対象の最大バイトサイズ(既定1MB)。
	/// webp/png/jpeg/gif かつ badge/static 未指定かつ寸法が目標以下かつこのサイズ以下なら
	/// デコード・再エンコードせず元バイト列を返す。
	#[serde(default = "default_passthrough_max_bytes")]
	passthrough_max_bytes: u64,
	/// DNS解決失敗のネガティブキャッシュTTL(秒、既定10)。
	/// 落ちているドメインへの連続リクエストが毎回1.5秒のDNSタイムアウトを踏むのを防ぐ。
	#[serde(default = "default_dns_negative_ttl_secs")]
	dns_negative_ttl_secs: u64,
	/// DNS解決のタイムアウト(ms、既定4000)。タイムアウト時は1回リトライする(合計最大約8秒)。
	#[serde(default = "default_dns_timeout_ms")]
	dns_timeout_ms: u64,
	/// DNSキャッシュのTTL(秒、既定300)。
	#[serde(default = "default_dns_ttl_secs")]
	dns_ttl_secs: u64,
	/// DNSキャッシュの最大エントリ数(既定1024)。
	#[serde(default = "default_dns_cache_max_entries")]
	dns_cache_max_entries: usize,
	/// JPEG出力用の品質(0-100、既定85)。webp_qualityの流用をやめる。
	#[serde(default = "default_jpeg_quality")]
	jpeg_quality: i32,
	/// WebPエンコードのmethod(0-6、既定4)。
	/// 値が小さいほどエンコードが速いが圧縮率が下がる。Pi等の低性能環境ではmethod=2を推奨。
	#[serde(default = "default_webp_method")]
	webp_method: i32,
	/// ダウンロードの最大同時接続数(既定24)。バースト時にオリジンへの同時接続が無制限にならないようにする。
	#[serde(default = "default_max_concurrent_downloads")]
	max_concurrent_downloads: usize,
	/// 同時ダウンロードの合計バイト予算(既定256MB)。
	/// load_all前に予約し、エンコード完了後に解放する。
	#[serde(default = "default_inflight_buffer_budget")]
	inflight_buffer_budget_bytes: u64,
	/// TCP接続タイムアウト(ms、既定3000)。全体タイムアウト(timeout)より小さく設定すること。
	#[serde(default = "default_connect_timeout_ms")]
	connect_timeout_ms: u64,
	/// 接続段階失敗時のリトライ前待機(ms、既定500)。SYN再送で瞬断窓を跨ぐ効果を狙う。
	#[serde(default = "default_fetch_retry_delay_ms")]
	fetch_retry_delay_ms: u64,
	/// 特定ホストへの要求を平滑化し、429後はRetry-Afterまで送信を止める。
	#[serde(default)]
	host_throttle: Option<HostThrottleConfig>,
	/// 接続できない上流ホストへの要求を一定時間即時失敗させる。省略時は無効。
	#[serde(default)]
	connect_breaker: Option<connect_breaker::ConnectBreakerConfig>,
	/// stale-if-error の保持上限(秒、既定86400=24時間)。
	/// TTL切れ後もこの期間はstaleとして保持し、フェッチ失敗時に返す。0で無効。
	#[serde(default = "default_cache_stale_max_secs")]
	cache_stale_max_secs: u64,
	/// 上流の元レスポンスを永続ディスクキャッシュに保存する。
	#[serde(default)]
	enable_source_cache: bool,
	#[serde(default = "default_source_cache_path")]
	source_cache_path: String,
	/// source cacheのディスク容量上限(既定25GiB)。
	#[serde(default = "default_source_cache_capacity_bytes")]
	source_cache_capacity_bytes: u64,
	/// source cacheの1エントリ本文上限(既定32MiB)。
	#[serde(default = "default_source_cache_entry_max_bytes")]
	source_cache_entry_max_bytes: u64,
	/// source cacheをfreshとして扱う時間(既定12時間)。
	#[serde(default = "default_source_cache_ttl_secs")]
	source_cache_ttl_secs: u64,
	/// fresh期限後に障害救済へ利用できる時間(既定24時間)。
	#[serde(default = "default_source_cache_stale_secs")]
	source_cache_stale_secs: u64,
	/// OTLP/HTTP metrics の送信先。未設定ならメトリクス送信を無効化する。
	/// シグナルパスを含む完全なURLを指定する。
	#[serde(default)]
	otlp_metrics_endpoint: Option<String>,
	/// OTLP metrics の送信間隔(ms、既定5000)。
	#[serde(default = "default_otlp_export_interval_ms")]
	otlp_export_interval_ms: u64,
	/// OpenTelemetry resource の service.name。
	#[serde(default = "default_otlp_service_name")]
	otlp_service_name: String,
}
fn default_slow_log_ms() -> u64 {
	50
}
fn default_true() -> bool {
	true
}
fn default_cache_max_bytes() -> u64 {
	128 * 1024 * 1024
}
fn default_cache_entry_max_bytes() -> u64 {
	5 * 1024 * 1024
}
fn default_cache_ttl_secs() -> u64 {
	3600
}
fn default_negative_cache_404_ttl_secs() -> u64 {
	3600
}
fn default_negative_cache_410_ttl_secs() -> u64 {
	86400
}
fn default_negative_cache_max_entries() -> usize {
	16384
}
fn default_passthrough_max_bytes() -> u64 {
	1024 * 1024
}
fn default_dns_negative_ttl_secs() -> u64 {
	10
}
fn default_dns_timeout_ms() -> u64 {
	4000
}
fn default_dns_ttl_secs() -> u64 {
	300
}
fn default_dns_cache_max_entries() -> usize {
	1024
}
fn default_jpeg_quality() -> i32 {
	85
}
fn default_webp_method() -> i32 {
	4
}
fn default_max_concurrent_downloads() -> usize {
	24
}
fn default_inflight_buffer_budget() -> u64 {
	256 * 1024 * 1024
}
fn default_connect_timeout_ms() -> u64 {
	3000
}
fn default_fetch_retry_delay_ms() -> u64 {
	500
}
fn default_cache_stale_max_secs() -> u64 {
	86400
}
fn default_source_cache_path() -> String {
	"/var/cache/media-proxy/source".to_owned()
}
fn default_source_cache_capacity_bytes() -> u64 {
	25 * 1024 * 1024 * 1024
}
fn default_source_cache_entry_max_bytes() -> u64 {
	32 * 1024 * 1024
}
fn default_source_cache_ttl_secs() -> u64 {
	12 * 60 * 60
}
fn default_source_cache_stale_secs() -> u64 {
	24 * 60 * 60
}
fn default_otlp_export_interval_ms() -> u64 {
	5000
}
fn default_otlp_service_name() -> String {
	env!("CARGO_PKG_NAME").to_owned()
}
#[derive(Clone, Debug, Deserialize)]
pub struct RequestParams {
	url: String,
	//#[serde(rename = "static")]
	r#static: Option<String>,
	emoji: Option<String>,
	avatar: Option<String>,
	preview: Option<String>,
	badge: Option<String>,
	fallback: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum FilterType {
	Nearest,
	Triangle,
	CatmullRom,
	Gaussian,
	Lanczos3,
}
impl From<FilterType> for image::imageops::FilterType {
	fn from(val: FilterType) -> Self {
		match val {
			FilterType::Nearest => image::imageops::Nearest,
			FilterType::Triangle => image::imageops::Triangle,
			FilterType::CatmullRom => image::imageops::CatmullRom,
			FilterType::Gaussian => image::imageops::Gaussian,
			FilterType::Lanczos3 => image::imageops::Lanczos3,
		}
	}
}
impl From<FilterType> for fast_image_resize::FilterType {
	fn from(val: FilterType) -> Self {
		match val {
			FilterType::Nearest => fast_image_resize::FilterType::Box,
			FilterType::Triangle => fast_image_resize::FilterType::Bilinear,
			FilterType::CatmullRom => fast_image_resize::FilterType::CatmullRom,
			FilterType::Gaussian => fast_image_resize::FilterType::Mitchell,
			FilterType::Lanczos3 => fast_image_resize::FilterType::Lanczos3,
		}
	}
}
async fn shutdown_signal() {
	use futures::{future::FutureExt, pin_mut};
	use tokio::signal;
	let ctrl_c = async {
		signal::ctrl_c()
			.await
			.expect("failed to install Ctrl+C handler");
	}
	.fuse();

	#[cfg(unix)]
	let terminate = async {
		signal::unix::signal(signal::unix::SignalKind::terminate())
			.expect("failed to install signal handler")
			.recv()
			.await;
	}
	.fuse();
	#[cfg(not(unix))]
	let terminate = std::future::pending::<()>().fuse();
	pin_mut!(ctrl_c, terminate);
	futures::select! {
		_ = ctrl_c => {},
		_ = terminate => {},
	}
}
fn init_otlp_metrics(config: &ConfigFile) -> Result<Option<SdkMeterProvider>, String> {
	let Some(endpoint) = config
		.otlp_metrics_endpoint
		.as_deref()
		.filter(|endpoint| !endpoint.trim().is_empty())
	else {
		return Ok(None);
	};
	if config.otlp_export_interval_ms == 0 {
		return Err("otlp_export_interval_ms must be greater than 0".to_owned());
	}
	if config.otlp_service_name.trim().is_empty() {
		return Err("otlp_service_name must not be empty".to_owned());
	}

	let exporter = opentelemetry_otlp::MetricExporter::builder()
		.with_http()
		.with_protocol(Protocol::HttpBinary)
		.with_endpoint(endpoint)
		.with_timeout(Duration::from_secs(3))
		.build()
		.map_err(|error| format!("failed to build OTLP metrics exporter: {error}"))?;
	let reader = PeriodicReader::builder(exporter)
		.with_interval(Duration::from_millis(config.otlp_export_interval_ms))
		.build();
	let resource = opentelemetry_sdk::Resource::builder()
		.with_service_name(config.otlp_service_name.clone())
		.build();
	let provider = SdkMeterProvider::builder()
		.with_resource(resource)
		.with_reader(reader)
		.build();

	Ok(Some(provider))
}
fn main() {
	let process_started = Instant::now();
	tracing_subscriber::fmt()
		.with_env_filter(
			tracing_subscriber::EnvFilter::try_from_default_env()
				.unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
		)
		.init();
	let config_path = match std::env::var("MEDIA_PROXY_CONFIG_PATH") {
		Ok(path) => {
			if path.is_empty() {
				"config.json".to_owned()
			} else {
				path
			}
		}
		Err(_) => "config.json".to_owned(),
	};
	if !std::path::Path::new(&config_path).exists() {
		let default_config=ConfigFile{
			bind_addr: "0.0.0.0:12766".to_owned(),
			timeout:10000,
			user_agent: "https://github.com/yojo-art/media-proxy-rs".to_owned(),
			max_size:32*1024*1024,
			proxy:None,
			filter_type:FilterType::Triangle,
			max_pixels:2048,
			append_headers:[
				"Content-Security-Policy:default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'".to_owned(),
				"Access-Control-Allow-Origin:*".to_owned(),
			].to_vec(),
			load_system_fonts:true,
			webp_quality: 75f32,
			encode_avif:false,
			allowed_networks:None,
			blocked_networks:None,
			blocked_hosts:None,
            unix_socket_permissions:None,
			slow_log_ms:default_slow_log_ms(),
			enable_cache:default_true(),
			cache_max_bytes:default_cache_max_bytes(),
			cache_entry_max_bytes:default_cache_entry_max_bytes(),
			cache_ttl_secs:default_cache_ttl_secs(),
			negative_cache_404_ttl_secs:default_negative_cache_404_ttl_secs(),
			negative_cache_410_ttl_secs:default_negative_cache_410_ttl_secs(),
			negative_cache_max_entries:default_negative_cache_max_entries(),
			passthrough_max_bytes:default_passthrough_max_bytes(),
			dns_negative_ttl_secs:default_dns_negative_ttl_secs(),
			dns_timeout_ms:default_dns_timeout_ms(),
			dns_ttl_secs:default_dns_ttl_secs(),
			dns_cache_max_entries:default_dns_cache_max_entries(),
			jpeg_quality:default_jpeg_quality(),
			webp_method:default_webp_method(),
			max_concurrent_downloads:default_max_concurrent_downloads(),
			inflight_buffer_budget_bytes:default_inflight_buffer_budget(),
			connect_timeout_ms:default_connect_timeout_ms(),
			fetch_retry_delay_ms:default_fetch_retry_delay_ms(),
			host_throttle:None,
			connect_breaker:None,
			cache_stale_max_secs:default_cache_stale_max_secs(),
			enable_source_cache:false,
			source_cache_path:default_source_cache_path(),
			source_cache_capacity_bytes:default_source_cache_capacity_bytes(),
			source_cache_entry_max_bytes:default_source_cache_entry_max_bytes(),
			source_cache_ttl_secs:default_source_cache_ttl_secs(),
			source_cache_stale_secs:default_source_cache_stale_secs(),
            otlp_metrics_endpoint:None,
            otlp_export_interval_ms:default_otlp_export_interval_ms(),
            otlp_service_name:default_otlp_service_name(),
        };
		let default_config = serde_json::to_string_pretty(&default_config).unwrap();
		std::fs::File::create(&config_path)
			.expect("create default config.json")
			.write_all(default_config.as_bytes())
			.unwrap();
	}
	let mut config: ConfigFile =
		serde_json::from_reader(std::fs::File::open(&config_path).unwrap()).unwrap();
	if let Ok(networks) = std::env::var("MEDIA_PROXY_ALLOWED_NETWORKS") {
		let mut allowed_networks = config.allowed_networks.take().unwrap_or_default();
		for networks in networks.split(",") {
			allowed_networks.push(networks.to_owned());
		}
		config.allowed_networks.replace(allowed_networks);
	}
	if let Ok(networks) = std::env::var("MEDIA_PROXY_BLOCKED_NETWORKS") {
		let mut blocked_networks = config.blocked_networks.take().unwrap_or_default();
		for networks in networks.split(",") {
			blocked_networks.push(networks.to_owned());
		}
		config.blocked_networks.replace(blocked_networks);
	}
	if let Ok(networks) = std::env::var("MEDIA_PROXY_BLOCKED_HOSTS") {
		let mut blocked_hosts = config.blocked_hosts.take().unwrap_or_default();
		for networks in networks.split(",") {
			blocked_hosts.push(networks.to_owned());
		}
		config.blocked_hosts.replace(blocked_hosts);
	}
	let dummy_png = Arc::new(include_bytes!("../asset/dummy.png").to_vec());
	let config = Arc::new(config);
	let meter_provider = match init_otlp_metrics(&config) {
		Ok(provider) => provider,
		Err(error) => {
			tracing::error!(%error, "設定エラー(OTLP metrics)");
			std::process::exit(1);
		}
	};
	if let Some(provider) = &meter_provider {
		opentelemetry::global::set_meter_provider(provider.clone());
		tracing::info!(
			endpoint = %config.otlp_metrics_endpoint.as_deref().unwrap_or_default(),
			interval_ms = config.otlp_export_interval_ms,
			service_name = %config.otlp_service_name,
			"OTLP metrics exporter enabled"
		);
	}
	// allowed_networks / blocked_networks / blocked_hosts のパースは起動時に1回だけ行う。
	// 不正な設定値はここで明確なエラーメッセージ付きに失敗させる。
	let network_policy = match NetworkPolicy::from_config(&config) {
		Ok(p) => Arc::new(p),
		Err(e) => {
			tracing::error!("設定エラー(network): {}", e);
			std::process::exit(1);
		}
	};
	let unix_socket_mode = match &config.unix_socket_permissions {
		Some(value) => match parse_unix_socket_mode(value) {
			Ok(mode) => mode,
			Err(error) => {
				tracing::error!(%error, "不正なunix_socket_permissions設定");
				std::process::exit(1);
			}
		},
		None => 0o666,
	};
	let dns_cache = Arc::new(DnsCache::new(
		Duration::from_secs(config.dns_ttl_secs),
		Duration::from_secs(config.dns_negative_ttl_secs),
		Duration::from_millis(config.dns_timeout_ms),
		config.dns_cache_max_entries,
	));
	let rt = tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.unwrap();
	let client = reqwest::ClientBuilder::new();
	let client = match &config.proxy {
		Some(url) => {
			tracing::warn!(
                "プロキシ利用時は接続先に対するSSRF再検証が適用されません。プロキシ側で同等のSSRF対策を行ってください"
            );
			let proxy = match reqwest::Proxy::all(url) {
				Ok(proxy) => proxy,
				Err(error) => {
					tracing::error!(proxy = ?url, %error, "不正なプロキシ設定");
					std::process::exit(1);
				}
			};
			client.proxy(proxy)
		}
		None => client,
	};
	// reqwestのDNS解決をDnsCacheに一本化する。
	// check_urlと実フェッチが同じキャッシュを共有し、1リクエストあたりのDNS解決を実質1回にする。
	let client = client.dns_resolver(Arc::new(ssrf::ValidatingResolver::new(
		dns_cache.clone(),
		network_policy.clone(),
		config.proxy.as_deref(),
	)));
	let client = client
		.connect_timeout(Duration::from_millis(config.connect_timeout_ms))
		.read_timeout(Duration::from_millis(config.timeout));
	if config.connect_timeout_ms >= config.timeout {
		tracing::warn!(
			connect_timeout_ms = config.connect_timeout_ms,
			timeout = config.timeout,
			"connect_timeout_ms >= timeout: リトライの余地がありません"
		);
	}
	let client = client
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.unwrap();
	let mut fontdb = resvg::usvg::fontdb::Database::new();
	if config.load_system_fonts {
		fontdb.load_system_fonts();
	}
	if std::path::Path::new("asset/font/").exists() {
		fontdb.load_fonts_dir("asset/font/");
	}
	fontdb.load_font_source(resvg::usvg::fontdb::Source::Binary(Arc::new(
		include_bytes!("../asset/font/Aileron-Light.otf"),
	)));
	let fontdb = Arc::new(fontdb);
	// let arg_tup=(client,config,dummy_png,fontdb);

	// CPU保護用セマフォ: decode/encodeのspawn_blocking区間のみ保持。
	let max_concurrent_encode = num_cpus::get().max(2);
	let encode_semaphore = Arc::new(Semaphore::new(max_concurrent_encode));
	// ダウンロード並列数制限: req.send()前〜 load_all完了まで保持。
	let download_semaphore = Arc::new(Semaphore::new(config.max_concurrent_downloads));
	// バイト予算: load_all前に予約、エンコード完了後に解放。
	let buffer_budget = Arc::new(Semaphore::new(config.inflight_buffer_budget_bytes as usize));
	let response_cache = Arc::new(ResponseCache::new(cache::CacheConfig {
		enabled: config.enable_cache,
		max_bytes: config.cache_max_bytes as usize,
		entry_max_bytes: config.cache_entry_max_bytes as usize,
		ttl: Duration::from_secs(config.cache_ttl_secs),
		stale_max: Duration::from_secs(config.cache_stale_max_secs),
	}));
	let negative_cache = Arc::new(cache::NegativeCache::new(cache::NegativeCacheConfig {
		enabled: config.enable_cache,
		max_entries: config.negative_cache_max_entries,
		not_found_ttl: Duration::from_secs(config.negative_cache_404_ttl_secs),
		gone_ttl: Duration::from_secs(config.negative_cache_410_ttl_secs),
	}));
	let source_cache = if config.enable_source_cache {
		let capacity_bytes =
			usize::try_from(config.source_cache_capacity_bytes).unwrap_or_else(|_| {
				tracing::error!(
					capacity_bytes = config.source_cache_capacity_bytes,
					"source cache容量をこのarchitectureで表現できません"
				);
				std::process::exit(1);
			});
		let max_entry_bytes =
			usize::try_from(config.source_cache_entry_max_bytes).unwrap_or_else(|_| {
				tracing::error!(
					max_entry_bytes = config.source_cache_entry_max_bytes,
					"source cacheのentry上限をこのarchitectureで表現できません"
				);
				std::process::exit(1);
			});
		match rt.block_on(source_cache::SourceCache::open(
			&config.source_cache_path,
			capacity_bytes,
			max_entry_bytes,
			Duration::from_secs(config.source_cache_ttl_secs),
			Duration::from_secs(config.source_cache_stale_secs),
		)) {
			Ok(cache) => Some(Arc::new(cache)),
			Err(error) => {
				tracing::error!(path = %config.source_cache_path, %error, "source cacheの初期化に失敗");
				std::process::exit(1);
			}
		}
	} else {
		None
	};
	let global_stats = Arc::new(GlobalStats::with_otlp(meter_provider.as_ref()));
	let host_throttle = match config
		.host_throttle
		.as_ref()
		.map(HostThrottle::new)
		.transpose()
	{
		Ok(throttle) => throttle.map(Arc::new),
		Err(error) => {
			tracing::error!(%error, "設定エラー(host_throttle)");
			std::process::exit(1);
		}
	};
	let connect_breaker = match config
		.connect_breaker
		.as_ref()
		.map(connect_breaker::ConnectBreaker::new)
		.transpose()
	{
		Ok(breaker) => breaker.map(Arc::new),
		Err(error) => {
			tracing::error!(%error, "設定エラー(connect_breaker)");
			std::process::exit(1);
		}
	};
	let arg_tup = (
		client,
		config,
		dummy_png,
		fontdb,
		encode_semaphore,
		network_policy,
		dns_cache,
		response_cache,
		download_semaphore,
		buffer_budget,
		global_stats,
		host_throttle,
		negative_cache,
		source_cache,
		connect_breaker,
	);
	let source_cache_for_shutdown = arg_tup.13.clone();
	let host_throttle_for_shutdown = arg_tup.11.clone();
	rt.block_on(async {
		if let Some(throttle) = arg_tup.11.clone() {
			if let Some(interval_duration) = throttle.observation_interval() {
				tokio::spawn(async move {
					let mut interval = tokio::time::interval(interval_duration);
					interval.tick().await;
					loop {
						interval.tick().await;
						for observation in throttle.take_observations().await {
							tracing::info!(
								host = observation.host,
								window_ms = interval_duration.as_millis() as u64,
								sends = observation.sends,
								responses_2xx = observation.responses_2xx,
								responses_429 = observation.responses_429,
								responses_other = observation.responses_other,
								throttled = observation.throttled,
								rejected = observation.rejected,
								wait_ms = observation.wait_ms,
								queue_depth = observation.queue_depth as u64,
								queue_peak = observation.queue_peak as u64,
								rate_per_second = observation.rate_per_second,
								tokens = observation.tokens,
								cooldown_remaining_ms = observation.cooldown_remaining_ms,
								recovering = observation.recovering,
								proactive_shadow = observation.shadow_enabled,
								proactive_wait_only = observation.proactive_wait_only,
								shadow_passed = observation.shadow_passed,
								shadow_passed_2xx = observation.shadow_passed_2xx,
								shadow_passed_responses = observation.shadow_passed_responses,
								shadow_waited_responses = observation.shadow_waited_responses,
								shadow_rejected_responses = observation.shadow_rejected_responses,
								shadow_passed_429 = observation.shadow_passed_429,
								shadow_waited_429 = observation.shadow_waited_429,
								shadow_rejected_429 = observation.shadow_rejected_429,
								shadow_waited = observation.shadow_waited,
								shadow_waited_2xx = observation.shadow_waited_2xx,
								shadow_rejected = observation.shadow_rejected,
								shadow_rejected_2xx = observation.shadow_rejected_2xx,
								shadow_wait_ms = observation.shadow_wait_ms,
								shadow_queue_peak = observation.shadow_queue_peak as u64,
								shadow_rate_per_second = observation.shadow_rate_per_second,
								shadow_tokens = observation.shadow_tokens,
								stale_instead_of_wait = observation.stale_instead_of_wait,
								stale_instead_of_reject = observation.stale_instead_of_reject,
								stale_instead_of_cooldown = observation.stale_instead_of_cooldown,
								drain_waited = observation.drain_waited,
								drain_fail_open = observation.drain_fail_open,
								fail_open_sends = observation.fail_open_sends,
								fail_open_2xx = observation.fail_open_2xx,
								fail_open_429 = observation.fail_open_429,
								"host_throttle_window"
							);
						}
					}
				});
			}
		}
		if let Some(metrics) = arg_tup.10.otlp.clone() {
			let response_cache = arg_tup.7.clone();
			let dns_cache = arg_tup.6.clone();
			let download_semaphore = arg_tup.8.clone();
			let cpu_semaphore = arg_tup.4.clone();
			let buffer_budget = arg_tup.9.clone();
			let download_limit = arg_tup.1.max_concurrent_downloads;
			let cpu_limit = max_concurrent_encode;
			let buffer_limit = arg_tup.1.inflight_buffer_budget_bytes as usize;
			let cache_capacity_bytes = arg_tup.1.cache_max_bytes;
			let source_cache = arg_tup.13.clone();
			let interval_ms = arg_tup.1.otlp_export_interval_ms;
			tokio::spawn(async move {
				let mut previous_evictions = (0, 0);
				let mut previous_source_cache_stats = source_cache::SourceCacheStats::default();
				let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
				loop {
					interval.tick().await;
					record_resource_metrics(
						&metrics,
						&response_cache,
						&dns_cache,
						&download_semaphore,
						download_limit,
						&cpu_semaphore,
						cpu_limit,
						&buffer_budget,
						buffer_limit,
						cache_capacity_bytes,
						source_cache.as_deref(),
						process_started,
						&mut previous_evictions,
						&mut previous_source_cache_stats,
					);
				}
			});
		}
		// --- 60秒ごとの定期統計ログ ---
		{
			let stats = arg_tup.10.clone();
			let encode_sem = arg_tup.4.clone();
			let dl_sem = arg_tup.8.clone();
			let buf_sem = arg_tup.9.clone();
			let resp_cache = arg_tup.7.clone();
			let negative_cache = arg_tup.12.clone();
			let connect_breaker = arg_tup.14.clone();
			let dns = arg_tup.6.clone();
			let max_encode = max_concurrent_encode;
			let max_dl = arg_tup.1.max_concurrent_downloads;
			let max_buf = arg_tup.1.inflight_buffer_budget_bytes as usize;
			tokio::spawn(async move {
				let mut interval = tokio::time::interval(Duration::from_secs(60));
				interval.tick().await; // 最初の tick は即時発火するのでスキップ
				loop {
					interval.tick().await;
					let (reqs, errs, hits, misses) = stats.swap_reset();
					let cache_evicted_reaccesses =
						stats.cache_evicted_reaccesses.swap(0, Ordering::Relaxed);
					let (fc, ft, fd, fr, fb, fth, fo, fbr) = stats.swap_reset_ferr();
					let (retry_att, retry_sav) = stats.swap_reset_retry();
					let upstream_429_rescue_attempts = stats
						.upstream_429_rescue_attempts
						.swap(0, Ordering::Relaxed);
					let upstream_429_retry_saved =
						stats.upstream_429_retry_saved.swap(0, Ordering::Relaxed);
					let upstream_429_stale_saved =
						stats.upstream_429_stale_saved.swap(0, Ordering::Relaxed);
					let upstream_429_unrescued =
						stats.upstream_429_unrescued.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_attempts = stats
						.throttle_deadline_fallback_attempts
						.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_acquired = stats
						.throttle_deadline_fallback_acquired
						.swap(0, Ordering::Relaxed);
					let throttle_initial_wait_timeouts = stats
						.throttle_initial_wait_timeouts
						.swap(0, Ordering::Relaxed);
					let throttle_429_retry_wait_timeouts = stats
						.throttle_429_retry_wait_timeouts
						.swap(0, Ordering::Relaxed);
					let throttle_connect_retry_wait_timeouts = stats
						.throttle_connect_retry_wait_timeouts
						.swap(0, Ordering::Relaxed);
					let throttle_wait_fail_open =
						stats.throttle_wait_fail_open.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_response_2xx = stats
						.throttle_deadline_fallback_response_2xx
						.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_response_429 = stats
						.throttle_deadline_fallback_response_429
						.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_response_other = stats
						.throttle_deadline_fallback_response_other
						.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_connect_timeout = stats
						.throttle_deadline_fallback_connect_timeout
						.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_body_error = stats
						.throttle_deadline_fallback_body_error
						.swap(0, Ordering::Relaxed);
					let throttle_deadline_fallback_request_deadline_exceeded = stats
						.throttle_deadline_fallback_request_deadline_exceeded
						.swap(0, Ordering::Relaxed);
					let (http1, http2) = stats.swap_reset_http();
					let stale_served = stats.cache_stale_served.swap(0, Ordering::Relaxed);
					let throttle_passed = stats.throttle_passed.swap(0, Ordering::Relaxed);
					let throttle_waited = stats.throttle_waited.swap(0, Ordering::Relaxed);
					let throttle_rejected = stats.throttle_rejected.swap(0, Ordering::Relaxed);
					let throttle_wait_ms = stats.throttle_wait_ms.swap(0, Ordering::Relaxed);
					let throttle_wait_max_ms =
						stats.throttle_wait_max_ms.swap(0, Ordering::Relaxed);
					let upstream_2xx = stats.upstream_2xx.swap(0, Ordering::Relaxed);
					let upstream_3xx = stats.upstream_3xx.swap(0, Ordering::Relaxed);
					let upstream_404 = stats.upstream_404.swap(0, Ordering::Relaxed);
					let upstream_410 = stats.upstream_410.swap(0, Ordering::Relaxed);
					let upstream_429 = stats.upstream_429.swap(0, Ordering::Relaxed);
					let upstream_other_4xx = stats.upstream_other_4xx.swap(0, Ordering::Relaxed);
					let upstream_5xx = stats.upstream_5xx.swap(0, Ordering::Relaxed);
					let dl_wait_ms = stats.dl_wait_ms.swap(0, Ordering::Relaxed);
					let dl_wait_max_ms = stats.dl_wait_max_ms.swap(0, Ordering::Relaxed);
					let cpu_wait_ms = stats.cpu_wait_ms.swap(0, Ordering::Relaxed);
					let cpu_wait_max_ms = stats.cpu_wait_max_ms.swap(0, Ordering::Relaxed);
					let ttfb_max_ms = stats.ttfb_max_ms.swap(0, Ordering::Relaxed);
					let body_max_ms = stats.body_max_ms.swap(0, Ordering::Relaxed);
					let decode_max_ms = stats.decode_max_ms.swap(0, Ordering::Relaxed);
					let encode_max_ms = stats.encode_max_ms.swap(0, Ordering::Relaxed);
					let dl_active_max = stats.dl_active_max.swap(0, Ordering::Relaxed);
					let cpu_active_max = stats.cpu_active_max.swap(0, Ordering::Relaxed);
					let buf_used_max_bytes = stats.buf_used_max_bytes.swap(0, Ordering::Relaxed);
					let perr_upstream_status =
						stats.perr_upstream_status.swap(0, Ordering::Relaxed);
					let decode_error = stats.decode_error.swap(0, Ordering::Relaxed);
					let encode_error = stats.encode_error.swap(0, Ordering::Relaxed);
					let size_reject = stats.size_reject.swap(0, Ordering::Relaxed);
					let policy_reject = stats.policy_reject.swap(0, Ordering::Relaxed);
					let internal_error = stats.internal_error.swap(0, Ordering::Relaxed);
					let passthrough_requests =
						stats.passthrough_requests.swap(0, Ordering::Relaxed);
					let output_jpeg = stats.output_jpeg.swap(0, Ordering::Relaxed);
					let output_png = stats.output_png.swap(0, Ordering::Relaxed);
					let output_webp = stats.output_webp.swap(0, Ordering::Relaxed);
					let output_avif = stats.output_avif.swap(0, Ordering::Relaxed);
					let output_other = stats.output_other.swap(0, Ordering::Relaxed);
					let processed_input_bytes =
						stats.processed_input_bytes.swap(0, Ordering::Relaxed);
					let processed_output_bytes =
						stats.processed_output_bytes.swap(0, Ordering::Relaxed);
					let static_requests = stats.static_requests.swap(0, Ordering::Relaxed);
					let static_hits = stats.static_hits.swap(0, Ordering::Relaxed);
					let static_misses = stats.static_misses.swap(0, Ordering::Relaxed);
					let static_joined = stats.static_joined.swap(0, Ordering::Relaxed);
					let static_cache_insertions =
						stats.static_cache_insertions.swap(0, Ordering::Relaxed);
					let static_output_bytes = stats.static_output_bytes.swap(0, Ordering::Relaxed);
					let dl_active = max_dl - dl_sem.available_permits();
					let cpu_active = max_encode - encode_sem.available_permits();
					let buf_used = max_buf - buf_sem.available_permits();
					let (cache_entries, cache_bytes) = resp_cache.stats();
					let negative_cache_entries = negative_cache.len();
					let (cache_capacity_evictions, cache_expired_evictions) =
						resp_cache.swap_reset_evictions();
					let dns_entries = dns.len();
					let (dns_retry_attempts, dns_retry_saved) = dns.swap_reset_retries();
					tracing::info!(
						requests = reqs,
						errors = errs,
						cache_hits = hits,
						cache_misses = misses,
						cache_evicted_reaccesses,
						dl_active = dl_active as u64,
						dl_max = max_dl as u64,
						cpu_active = cpu_active as u64,
						cpu_max = max_encode as u64,
						buf_used_mb = (buf_used / (1024 * 1024)) as u64,
						buf_max_mb = (max_buf / (1024 * 1024)) as u64,
						cache_entries = cache_entries as u64,
						cache_bytes = cache_bytes as u64,
						cache_capacity_evictions,
						cache_expired_evictions,
						negative_cache_entries = negative_cache_entries as u64,
						dns_entries = dns_entries as u64,
						dns_retry_attempts,
						dns_retry_saved,
						ferr_connect = fc,
						ferr_timeout = ft,
						ferr_dns = fd,
						ferr_reset = fr,
						ferr_body = fb,
						ferr_throttle = fth,
						ferr_other = fo,
						ferr_breaker = fbr,
						connect_breaker_open_hosts = connect_breaker
							.as_ref()
							.map_or(0, |breaker| breaker.open_hosts() as u64),
						throttle_passed,
						throttle_waited,
						throttle_rejected,
						throttle_wait_ms,
						throttle_wait_max_ms,
						retry_attempts = retry_att,
						retry_saved = retry_sav,
						upstream_429_rescue_attempts,
						upstream_429_retry_saved,
						upstream_429_stale_saved,
						upstream_429_unrescued,
						throttle_deadline_fallback_attempts,
						throttle_deadline_fallback_acquired,
						throttle_initial_wait_timeouts,
						throttle_429_retry_wait_timeouts,
						throttle_connect_retry_wait_timeouts,
						throttle_wait_fail_open,
						throttle_deadline_fallback_response_2xx,
						throttle_deadline_fallback_response_429,
						throttle_deadline_fallback_response_other,
						throttle_deadline_fallback_connect_timeout,
						throttle_deadline_fallback_body_error,
						throttle_deadline_fallback_request_deadline_exceeded,
						http1_responses = http1,
						http2_responses = http2,
						cache_stale_served = stale_served,
						upstream_2xx,
						upstream_3xx,
						upstream_404,
						upstream_410,
						upstream_429,
						upstream_other_4xx,
						upstream_5xx,
						dl_wait_ms,
						dl_wait_max_ms,
						cpu_wait_ms,
						cpu_wait_max_ms,
						upstream_ttfb_max_ms = ttfb_max_ms,
						body_max_ms,
						decode_max_ms,
						encode_max_ms,
						dl_active_max,
						cpu_active_max,
						buf_used_max_mb = buf_used_max_bytes / (1024 * 1024),
						perr_upstream_status,
						decode_error,
						encode_error,
						size_reject,
						policy_reject,
						internal_error,
						passthrough_requests,
						output_jpeg,
						output_png,
						output_webp,
						output_avif,
						output_other,
						processed_input_bytes,
						processed_output_bytes,
						static_requests,
						static_hits,
						static_misses,
						static_joined,
						static_cache_insertions,
						static_output_bytes,
						"periodic_stats"
					);
				}
			});
		}
		let bind_addr = arg_tup.1.bind_addr.clone();
		let app = Router::new();
		let app = app.route(
			"/healthz",
			axum::routing::get(|| async { (axum::http::StatusCode::OK, "ok") }),
		);
		let arg_tup0 = arg_tup.clone();
		let app = app.route(
			"/",
			axum::routing::get(move |uri, headers, parms| {
				get_file(None, uri, headers, arg_tup0.clone(), parms)
			}),
		);
		let app = app.route(
			"/{*path}",
			axum::routing::get(move |path, uri, headers, parms| {
				get_file(Some(path), uri, headers, arg_tup.clone(), parms)
			}),
		);
		let app = app.layer(tower_http::catch_panic::CatchPanicLayer::new());
		match parse_bind_addr(&bind_addr) {
			Ok(BindTarget::Tcp(address)) => {
				let listener = match tokio::net::TcpListener::bind(address).await {
					Ok(listener) => listener,
					Err(error) => {
						tracing::error!(%address, %error, "TCPソケットのbindに失敗");
						std::process::exit(1);
					}
				};
				tracing::info!(%address, "listening");
				axum::serve(listener, app.into_make_service())
					.with_graceful_shutdown(shutdown_signal())
					.await
					.unwrap();
			}
			Ok(BindTarget::Unix(path)) => {
				#[cfg(not(unix))]
				{
					let _ = path;
					tracing::error!("Unix domain socketはUnix環境でのみ利用できます");
					std::process::exit(1);
				}
				#[cfg(unix)]
				serve_on_unix_socket(app, &path, unix_socket_mode).await;
			}
			Err(error) => {
				tracing::error!(%error, "不正なbind_addr設定");
				std::process::exit(1);
			}
		}
	});
	if let Some(throttle) = &host_throttle_for_shutdown {
		rt.block_on(throttle.take_observations());
	}
	if let Some(source_cache) = &source_cache_for_shutdown {
		if let Err(error) = rt.block_on(source_cache.close()) {
			tracing::warn!(%error, "source cacheのcloseに失敗");
		}
	}
	if let Some(provider) = meter_provider {
		if let Err(error) = provider.shutdown_with_timeout(Duration::from_secs(3)) {
			tracing::warn!(%error, "OTLP metrics exporter shutdown failed");
		}
	}
}

enum BindTarget {
	Tcp(SocketAddr),
	Unix(PathBuf),
}

fn parse_bind_addr(value: &str) -> Result<BindTarget, String> {
	let value = value.trim();
	if let Some(path) = value.strip_prefix("unix://") {
		if path.is_empty() {
			return Err(format!("invalid bind_addr {value:?}: empty socket path"));
		}
		return Ok(BindTarget::Unix(PathBuf::from(path)));
	}
	if let Some(path) = value.strip_prefix("unix:") {
		if path.is_empty() {
			return Err(format!("invalid bind_addr {value:?}: empty socket path"));
		}
		return Ok(BindTarget::Unix(PathBuf::from(path)));
	}
	if let Ok(address) = value.parse::<SocketAddr>() {
		return Ok(BindTarget::Tcp(address));
	}
	if value.contains('/') || value.ends_with(".sock") {
		tracing::warn!(bind_addr = ?value, "schemeなしのbind_addrをUnix domain socketとして扱います。unix://を指定してください");
		return Ok(BindTarget::Unix(PathBuf::from(value)));
	}
	Err(format!(
		"invalid bind_addr {value:?}: expected \"IP:port\" or \"unix:///path/to.sock\""
	))
}

fn parse_unix_socket_mode(value: &str) -> Result<u32, String> {
	let value = value.trim();
	let digits = value.strip_prefix("0o").unwrap_or(value);
	if digits.is_empty() || !digits.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
		return Err(format!("{value:?}: expected octal permission bits"));
	}
	let mode = u32::from_str_radix(digits, 8).map_err(|error| format!("{value:?}: {error}"))?;
	if mode > 0o777 {
		return Err(format!("{value:?}: out of range (expected 0..=0777)"));
	}
	Ok(mode)
}

#[cfg(unix)]
async fn serve_on_unix_socket(app: Router, path: &Path, mode: u32) {
	use std::os::unix::fs::PermissionsExt;

	if let Some(parent) = path.parent() {
		if !parent.as_os_str().is_empty() {
			if let Err(error) = tokio::fs::create_dir_all(parent).await {
				tracing::error!(path = %parent.display(), %error, "Unix socketディレクトリの作成に失敗");
				std::process::exit(1);
			}
		}
	}
	match tokio::fs::symlink_metadata(path).await {
		Ok(_) => {
			if let Err(error) = tokio::fs::remove_file(path).await {
				tracing::error!(path = %path.display(), %error, "既存Unix socketの削除に失敗");
				std::process::exit(1);
			}
		}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
		Err(error) => {
			tracing::error!(path = %path.display(), %error, "Unix socketパスの確認に失敗");
			std::process::exit(1);
		}
	}
	let listener = match tokio::net::UnixListener::bind(path) {
		Ok(listener) => listener,
		Err(error) => {
			tracing::error!(path = %path.display(), %error, "Unix socketのbindに失敗");
			std::process::exit(1);
		}
	};
	if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
		tracing::error!(path = %path.display(), mode = format_args!("{mode:o}"), %error, "Unix socketの権限設定に失敗");
		std::process::exit(1);
	}
	tracing::info!(path = %path.display(), "listening on Unix domain socket");
	axum::serve(listener, app.into_make_service())
		.with_graceful_shutdown(shutdown_signal())
		.await
		.unwrap();
}
/// タイムアウト由来のネガティブキャッシュの短いTTL。
const DNS_TIMEOUT_NEGATIVE_TTL: Duration = Duration::from_secs(2);
const RESOURCE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// stale-while-error の上限倍率(元TTLのこの倍までstaleエントリを使う)。
const DNS_STALE_FACTOR: u32 = 10;

/// 起動時に1度だけパースするネットワークポリシー。
/// check_url には Arc の参照として渡す(リクエストごとの再パースをしない)。
pub struct NetworkPolicy {
	/// 組み込み遮断レンジ(allowedが無ければ遮断)。
	ipv4_blocked_default: IpRange<Ipv4Net>,
	allowed_networks: Option<IpRange<Ipv4Net>>,
	blocked_networks: Option<IpRange<Ipv4Net>>,
	allowed_networks_v6: Option<IpRange<Ipv6Net>>,
	blocked_networks_v6: Option<IpRange<Ipv6Net>>,
	/// 小文字化済みの遮断ホスト集合。
	blocked_hosts: HashSet<String>,
}
impl NetworkPolicy {
	fn normalize_host(host: &str) -> String {
		let host = host.trim_end_matches('.');
		let host = host
			.strip_prefix('[')
			.and_then(|host| host.strip_suffix(']'))
			.unwrap_or(host);
		host.to_lowercase()
	}

	fn parse_ranges(
		list: &[String],
		label: &str,
	) -> Result<(IpRange<Ipv4Net>, IpRange<Ipv6Net>), String> {
		let mut v4_ranges = IpRange::new();
		let mut v6_ranges = IpRange::new();
		for s in list {
			let net: IpNet = s
				.parse()
				.map_err(|e| format!("{} の不正な値 {:?}: {}", label, s, e))?;
			match net {
				IpNet::V4(net) => {
					v4_ranges.add(net);
				}
				IpNet::V6(net) => {
					v6_ranges.add(net);
				}
			}
		}
		v4_ranges.simplify();
		v6_ranges.simplify();
		Ok((v4_ranges, v6_ranges))
	}
	pub fn from_config(config: &ConfigFile) -> Result<Self, String> {
		let (ipv4_blocked_default, _) = Self::parse_ranges(
			&[
				"10.0.0.0/8".to_owned(),
				"172.16.0.0/12".to_owned(),
				"192.168.0.0/16".to_owned(),
				"127.0.0.0/8".to_owned(),
				"169.254.0.0/16".to_owned(),
				"100.64.0.0/10".to_owned(),
				"0.0.0.0/8".to_owned(),
				"192.0.0.0/24".to_owned(),
				"192.0.2.0/24".to_owned(),
				"198.18.0.0/15".to_owned(),
				"198.51.100.0/24".to_owned(),
				"203.0.113.0/24".to_owned(),
				"224.0.0.0/4".to_owned(),
				"240.0.0.0/4".to_owned(),
			],
			"builtin blocked range",
		)?;
		let (allowed_networks, allowed_networks_v6) = match &config.allowed_networks {
			Some(list) => {
				let (v4, v6) = Self::parse_ranges(list, "allowed_networks")?;
				(Some(v4), Some(v6))
			}
			None => (None, None),
		};
		let (blocked_networks, blocked_networks_v6) = match &config.blocked_networks {
			Some(list) => {
				let (v4, v6) = Self::parse_ranges(list, "blocked_networks")?;
				(Some(v4), Some(v6))
			}
			None => (None, None),
		};
		let blocked_hosts = config
			.blocked_hosts
			.as_ref()
			.map(|hosts| hosts.iter().map(|h| Self::normalize_host(h)).collect())
			.unwrap_or_default();
		Ok(Self {
			ipv4_blocked_default,
			allowed_networks,
			blocked_networks,
			allowed_networks_v6,
			blocked_networks_v6,
			blocked_hosts,
		})
	}
	pub(crate) fn is_host_blocked(&self, host: &str) -> bool {
		let host = Self::normalize_host(host);
		self.blocked_hosts.iter().any(|entry| {
			if let Some(suffix) = entry.strip_prefix('.') {
				host.ends_with(&format!(".{}", suffix))
			} else {
				host == *entry || host.ends_with(&format!(".{}", entry))
			}
		})
	}
	/// IPv4アドレスの遮断判定。allowed_networks は遮断より優先。
	fn check_ipv4(&self, ip: &std::net::Ipv4Addr) -> Result<(), String> {
		if let Some(block) = &self.blocked_networks {
			if block.contains(ip) {
				return Err("Blocked address".to_owned());
			}
		}
		if self.ipv4_blocked_default.contains(ip) {
			let allow = self
				.allowed_networks
				.as_ref()
				.is_some_and(|a| a.contains(ip));
			if !allow {
				return Err("Blocked address".to_owned());
			}
		}
		Ok(())
	}
	pub(crate) fn check_ip(&self, ip: IpAddr) -> Result<(), String> {
		match ip {
			IpAddr::V4(v4) => self.check_ipv4(&v4),
			IpAddr::V6(v6) => {
				if self
					.blocked_networks_v6
					.as_ref()
					.is_some_and(|ranges| ranges.contains(&v6))
				{
					return Err("Blocked address".to_owned());
				}
				let segments = v6.segments();
				if segments[0] == 0x2001 && segments[1] == 0 {
					return Err("Blocked address".to_owned());
				}
				if let Some(v4) = ipv6_embedded_ipv4(&v6) {
					return self.check_ipv4(&v4);
				}
				if v6.is_multicast()
					|| v6.is_unicast_link_local()
					|| v6.is_loopback()
					|| v6.is_unspecified()
					|| v6.is_unique_local()
				{
					if self
						.allowed_networks_v6
						.as_ref()
						.is_some_and(|ranges| ranges.contains(&v6))
					{
						return Ok(());
					}
					return Err("Blocked address".to_owned());
				}
				Ok(())
			}
		}
	}
}

fn ipv6_embedded_ipv4(v6: &std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
	if let Some(v4) = v6.to_ipv4() {
		return Some(v4);
	}
	let segments = v6.segments();
	if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0] {
		return Some(std::net::Ipv4Addr::new(
			(segments[6] >> 8) as u8,
			segments[6] as u8,
			(segments[7] >> 8) as u8,
			segments[7] as u8,
		));
	}
	if segments[0] == 0x2002 {
		return Some(std::net::Ipv4Addr::new(
			(segments[1] >> 8) as u8,
			segments[1] as u8,
			(segments[2] >> 8) as u8,
			segments[2] as u8,
		));
	}
	if segments[..6] == [0, 0, 0, 0, 0xffff, 0] {
		return Some(std::net::Ipv4Addr::new(
			(segments[6] >> 8) as u8,
			segments[6] as u8,
			(segments[7] >> 8) as u8,
			segments[7] as u8,
		));
	}
	if (segments[4] == 0 || segments[4] == 0x0200) && segments[5] == 0x5efe {
		return Some(std::net::Ipv4Addr::new(
			(segments[6] >> 8) as u8,
			segments[6] as u8,
			(segments[7] >> 8) as u8,
			segments[7] as u8,
		));
	}
	None
}

struct DnsCacheEntry {
	resolved_at: Instant,
	ips: Result<Vec<IpAddr>, String>,
	/// タイムアウト由来の失敗かどうか(ネガティブキャッシュTTLの選別に使う)。
	is_timeout: bool,
}

/// DNS解決結果のキャッシュ状態(ログ用)。
#[derive(Clone, Copy)]
pub enum DnsHitStatus {
	/// キャッシュヒット(TTL内)。
	Hit,
	/// TTL切れだが再解決失敗のため期限切れの値を使用。
	Stale,
	/// キャッシュミス(新規解決)。
	Miss,
}
impl std::fmt::Display for DnsHitStatus {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			DnsHitStatus::Hit => write!(f, "hit"),
			DnsHitStatus::Stale => write!(f, "stale"),
			DnsHitStatus::Miss => write!(f, "miss"),
		}
	}
}

/// DNS singleflight の broadcast で送受信する型。
type DnsResult = Result<Vec<IpAddr>, String>;

/// host -> 解決済みIPの簡易キャッシュ(TTL付き・上限付き・singleflight・stale-while-error)。
pub struct DnsCache {
	inner: RwLock<HashMap<String, DnsCacheEntry>>,
	ttl: Duration,
	negative_ttl: Duration,
	dns_timeout: Duration,
	max_entries: usize,
	/// singleflight: 進行中のDNS解決。同一ホストへの並列lookup_hostを1本に束ねる。
	inflight: Mutex<HashMap<String, tokio::sync::broadcast::Sender<DnsResult>>>,
	lookup_semaphore: Arc<Semaphore>,
	retry_attempts: AtomicU64,
	retry_saved: AtomicU64,
}

struct DnsFlightGuard<'a> {
	cache: &'a DnsCache,
	host: String,
	tx: tokio::sync::broadcast::Sender<DnsResult>,
	active: bool,
}
impl DnsFlightGuard<'_> {
	fn complete(mut self) {
		self.remove_if_current();
		self.active = false;
	}
	fn remove_if_current(&self) {
		let mut inflight = self
			.cache
			.inflight
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let is_current = inflight
			.get(&self.host)
			.is_some_and(|tx| tx.same_channel(&self.tx));
		if is_current {
			inflight.remove(&self.host);
		}
	}
}
impl Drop for DnsFlightGuard<'_> {
	fn drop(&mut self) {
		if self.active {
			self.remove_if_current();
		}
	}
}
impl DnsCache {
	pub fn new(
		ttl: Duration,
		negative_ttl: Duration,
		dns_timeout: Duration,
		max_entries: usize,
	) -> Self {
		Self {
			inner: RwLock::new(HashMap::new()),
			ttl,
			negative_ttl,
			dns_timeout,
			max_entries,
			inflight: Mutex::new(HashMap::new()),
			lookup_semaphore: Arc::new(Semaphore::new(128)),
			retry_attempts: AtomicU64::new(0),
			retry_saved: AtomicU64::new(0),
		}
	}
	/// エントリのTTLを返す。タイムアウト由来の失敗は短いTTL(2秒)、確定的失敗はnegative_ttl。
	fn entry_ttl(&self, entry: &DnsCacheEntry) -> Duration {
		match &entry.ips {
			Ok(_) => self.ttl,
			Err(_) => {
				if entry.is_timeout {
					DNS_TIMEOUT_NEGATIVE_TTL
				} else {
					self.negative_ttl
				}
			}
		}
	}
	/// stale-while-error の上限判定。成功エントリが元TTLのDNS_STALE_FACTOR倍以内なら stale として使える。
	fn is_stale_usable(&self, entry: &DnsCacheEntry) -> bool {
		entry.ips.is_ok() && entry.resolved_at.elapsed() < self.ttl * DNS_STALE_FACTOR
	}

	/// DNSキャッシュのエントリ数を返す(統計ログ用)。
	pub(crate) fn len(&self) -> usize {
		self.inner.try_read().map(|m| m.len()).unwrap_or(0)
	}
	pub(crate) fn swap_reset_retries(&self) -> (u64, u64) {
		(
			self.retry_attempts.swap(0, Ordering::Relaxed),
			self.retry_saved.swap(0, Ordering::Relaxed),
		)
	}

	/// hostを非同期解決する。TTL内はキャッシュを返す。singleflight付き。
	/// タイムアウト時は1回リトライする。
	pub async fn resolve(
		&self,
		host: &str,
		port: u16,
	) -> Result<(Vec<IpAddr>, DnsHitStatus), String> {
		// --- キャッシュヒット判定 ---
		{
			let map = self.inner.read().await;
			if let Some(entry) = map.get(host) {
				let ttl = self.entry_ttl(entry);
				if entry.resolved_at.elapsed() < ttl {
					match &entry.ips {
						Ok(ips) => return Ok((ips.clone(), DnsHitStatus::Hit)),
						Err(e) => return Err(e.clone()),
					}
				}
			}
		}
		// --- singleflight: 既に進行中なら合流、そうでなければ自分が処理開始 ---
		let rx_opt = self.try_subscribe(host);
		if let Some(mut rx) = rx_opt {
			if let Ok(Ok(result)) = tokio::time::timeout(self.dns_timeout, rx.recv()).await {
				match result {
					Ok(ips) => return Ok((ips, DnsHitStatus::Miss)),
					Err(e) => return self.try_stale_or_err(host, e).await,
				}
			}
			self.remove_inflight_if_current(host, &rx);
			// broadcast側がdropまたは応答しない→自分で解決にフォールスルー
		}
		// --- singleflight: 処理開始を登録(race check込み) ---
		let tx = match self.register_or_subscribe(host) {
			Err(mut rx) => {
				// 別タスクが先に登録した→合流
				if let Ok(Ok(result)) = tokio::time::timeout(self.dns_timeout, rx.recv()).await {
					match result {
						Ok(ips) => return Ok((ips, DnsHitStatus::Miss)),
						Err(e) => return self.try_stale_or_err(host, e).await,
					}
				}
				self.remove_inflight_if_current(host, &rx);
				// broadcast側がdropまたは応答しない→自分で解決にフォールスルー(txを登録)
				self.force_register(host)
			}
			Ok(tx) => tx,
		};
		let flight_guard = DnsFlightGuard {
			cache: self,
			host: host.to_owned(),
			tx: tx.clone(),
			active: true,
		};
		// --- 実際のDNS解決(リトライ1回付き) ---
		let result = self.do_lookup(host, port).await;
		let result = match &result {
			Err(e) if e.contains("timeout") => {
				// タイムアウト→1回リトライ
				self.retry_attempts.fetch_add(1, Ordering::Relaxed);
				let retry = self.do_lookup(host, port).await;
				if retry.is_ok() {
					self.retry_saved.fetch_add(1, Ordering::Relaxed);
				}
				retry
			}
			_ => result,
		};
		let is_timeout = matches!(&result,Err(e) if e.contains("timeout"));
		// --- キャッシュ格納 ---
		{
			let mut map = self.inner.write().await;
			if map.len() >= self.max_entries && !map.contains_key(host) {
				map.retain(|_, e| {
					let ttl = self.entry_ttl(e);
					// stale-while-error用に成功エントリは長めに保持
					if e.ips.is_ok() {
						e.resolved_at.elapsed() < self.ttl * DNS_STALE_FACTOR
					} else {
						e.resolved_at.elapsed() < ttl
					}
				});
				if map.len() >= self.max_entries {
					if let Some(k) = map.keys().next().cloned() {
						map.remove(&k);
					}
				}
			}
			map.insert(
				host.to_owned(),
				DnsCacheEntry {
					resolved_at: Instant::now(),
					ips: result.clone(),
					is_timeout,
				},
			);
		}
		// --- singleflight: 結果を通知して inflight から削除 ---
		let _ = tx.send(result.clone());
		flight_guard.complete();
		// --- 結果を返す(失敗時はstaleを試す) ---
		match result {
			Ok(addrs) => Ok((addrs, DnsHitStatus::Miss)),
			Err(e) => self.try_stale_or_err(host, e).await,
		}
	}

	/// 1回のlookup_host実行(タイムアウト付き)。
	async fn do_lookup(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
		let permit = self
			.lookup_semaphore
			.clone()
			.acquire_owned()
			.await
			.map_err(|_| "dns semaphore closed".to_owned())?;
		let host_port = format!("{}:{}", host, port);
		let mut lookup_task = tokio::spawn(tokio::net::lookup_host(host_port));
		let outcome = tokio::select! {
			result = &mut lookup_task => Some(result),
			_ = tokio::time::sleep(self.dns_timeout) => None,
		};
		match outcome {
			Some(Ok(Ok(iter))) => {
				let addrs: Vec<_> = iter.map(|sa| sa.ip()).collect();
				if addrs.is_empty() {
					Err("dns lookup: no address".to_owned())
				} else {
					Ok(addrs)
				}
			}
			Some(Ok(Err(error))) => Err(format!("dns lookup error: {}", error)),
			Some(Err(_)) => Err("dns lookup task failed".to_owned()),
			None => {
				tokio::spawn(async move {
					let _ = lookup_task.await;
					drop(permit);
				});
				Err("dns lookup timeout".to_owned())
			}
		}
	}

	/// singleflight: 進行中の解決があればsubscribeする(同期・MutexGuardがawaitをまたがない)。
	fn try_subscribe(&self, host: &str) -> Option<tokio::sync::broadcast::Receiver<DnsResult>> {
		let inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
		inflight.get(host).map(|tx| tx.subscribe())
	}
	/// singleflight: 自分が処理開始を登録する。既に別タスクが登録済みならそのrxを返す。
	fn register_or_subscribe(
		&self,
		host: &str,
	) -> Result<
		tokio::sync::broadcast::Sender<DnsResult>,
		tokio::sync::broadcast::Receiver<DnsResult>,
	> {
		let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(tx) = inflight.get(host) {
			Err(tx.subscribe())
		} else {
			let (tx, _) = tokio::sync::broadcast::channel(1);
			inflight.insert(host.to_owned(), tx.clone());
			Ok(tx)
		}
	}
	/// singleflight: 強制的にtxを登録する(raceで合流が全て失敗した場合のフォールバック)。
	fn force_register(&self, host: &str) -> tokio::sync::broadcast::Sender<DnsResult> {
		let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
		let (tx, _) = tokio::sync::broadcast::channel(1);
		inflight.insert(host.to_owned(), tx.clone());
		tx
	}
	fn remove_inflight_if_current(
		&self,
		host: &str,
		rx: &tokio::sync::broadcast::Receiver<DnsResult>,
	) {
		let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
		let is_current = inflight
			.get(host)
			.is_some_and(|tx| rx.same_channel(&tx.subscribe()));
		if is_current {
			inflight.remove(host);
		}
	}

	/// 解決失敗時にstaleエントリがあればそれを返す。なければエラー。
	async fn try_stale_or_err(
		&self,
		host: &str,
		err: String,
	) -> Result<(Vec<IpAddr>, DnsHitStatus), String> {
		let map = self.inner.read().await;
		if let Some(entry) = map.get(host) {
			if self.is_stale_usable(entry) {
				if let Ok(ips) = &entry.ips {
					return Ok((ips.clone(), DnsHitStatus::Stale));
				}
			}
		}
		Err(err)
	}
}
enum CheckUrlError {
	InvalidUrl(String),
	UnsupportedScheme(String),
	PolicyDenied(String),
	ResolveFailed(String),
}
impl CheckUrlError {
	fn as_header(&self) -> &'static str {
		match self {
			Self::InvalidUrl(_) => "InvalidUrl",
			Self::UnsupportedScheme(_) => "UnsupportedScheme",
			Self::PolicyDenied(_) => "PolicyDenied",
			Self::ResolveFailed(_) => "ResolveFailed",
		}
	}
	fn detail(&self) -> &str {
		match self {
			Self::InvalidUrl(detail)
			| Self::UnsupportedScheme(detail)
			| Self::PolicyDenied(detail)
			| Self::ResolveFailed(detail) => detail,
		}
	}
	fn is_resolve_failed(&self) -> bool {
		matches!(self, Self::ResolveFailed(_))
	}
}

async fn check_url(
	policy: &NetworkPolicy,
	dns_cache: &DnsCache,
	url: impl AsRef<str>,
) -> Result<(DnsHitStatus, u16, u16), CheckUrlError> {
	let u = reqwest::Url::from_str(url.as_ref()).map_err(|error| {
		tracing::debug!(url = ?url.as_ref(), %error, "URL validation failed");
		CheckUrlError::InvalidUrl(error.to_string())
	})?;
	match u.scheme().to_lowercase().as_str() {
		"http" | "https" => {}
		scheme => {
			tracing::debug!(url = ?url.as_ref(), scheme, "unsupported URL scheme");
			return Err(CheckUrlError::UnsupportedScheme(scheme.to_owned()));
		}
	}
	let host = u
		.host_str()
		.ok_or_else(|| CheckUrlError::InvalidUrl("no host".to_owned()))?;
	if policy.is_host_blocked(host) {
		return Err(CheckUrlError::PolicyDenied("Blocked address".to_owned()));
	}
	let host = NetworkPolicy::normalize_host(host);
	let port = u
		.port_or_known_default()
		.ok_or_else(|| CheckUrlError::InvalidUrl("no port".to_owned()))?;
	// 同期DNS(to_socket_addrs)を廃止し、非同期解決+独自タイムアウトに置き換え。
	let (ips, dns_cache_hit) = dns_cache
		.resolve(&host, port)
		.await
		.map_err(CheckUrlError::ResolveFailed)?;
	let mut v4_count: u16 = 0;
	let mut v6_count: u16 = 0;
	for ip in &ips {
		match ip {
			IpAddr::V4(_) => {
				v4_count += 1;
			}
			IpAddr::V6(_) => {
				v6_count += 1;
			}
		}
	}
	if ips.is_empty() {
		return Err(CheckUrlError::PolicyDenied("Blocked address".to_owned()));
	}
	for ip in ips {
		policy.check_ip(ip).map_err(CheckUrlError::PolicyDenied)?;
	}
	Ok((dns_cache_hit, v4_count, v6_count))
}
/// 1リクエストの各フェーズ所要時間と付随情報。Arc<Mutex<>> で get_file と
/// RequestContext(spawn_blocking 内も含む)で共有する。
#[derive(Default)]
struct PhaseTimings {
	dns_hit: Option<DnsHitStatus>,
	cache_result: Option<CacheResult>,
	passthrough: bool,
	check: Duration,
	/// permit待ちの合計。
	wait: Duration,
	/// ダウンロードセマフォの待機時間。
	dl_wait: Duration,
	/// CPUセマフォの待機時間。
	cpu_wait: Duration,
	/// バッファ予算セマフォの待機時間。
	buffer_wait: Duration,
	/// TTFB(送信開始〜レスポンスヘッダ受信)。
	ttfb: Duration,
	/// ボディ受信時間。
	body: Duration,
	decode: Duration,
	encode: Duration,
	anim: bool,
	anim_frames: u32,
	anim_in_bytes: usize,
	anim_out_bytes: usize,
	/// fetchエラーの分類+詳細(正常時はNone)。
	fetch_err: Option<String>,
	/// DNS解決結果のIPv4アドレス数。
	dns_v4: u16,
	/// DNS解決結果のIPv6アドレス数。
	dns_v6: u16,
	/// 接続リトライが実行された。
	retried: bool,
	/// 接続リトライ後の上流sendが成功した。
	fetch_retry_succeeded: bool,
	/// レスポンスのHTTPバージョン(例: "1.1", "2")。
	http_version: Option<&'static str>,
	/// 上流が返したHTTPステータス。上流応答前の失敗ではNone。
	upstream_status: Option<u16>,
}
/// 計測対象フェーズ(decode/encode は複数の return を持つ関数が多いため Drop で計測する)。
pub(crate) enum Phase {
	Decode,
	Encode,
}
/// スコープ離脱時に経過時間を該当フェーズへ加算するガード。
/// self を借用せず Arc を複製して保持するため、&mut self のメソッド内でも使える。
pub(crate) struct PhaseGuard {
	timings: Arc<Mutex<PhaseTimings>>,
	start: Instant,
	phase: Phase,
}
impl Drop for PhaseGuard {
	fn drop(&mut self) {
		if let Ok(mut t) = self.timings.lock() {
			let e = self.start.elapsed();
			match self.phase {
				Phase::Decode => t.decode += e,
				Phase::Encode => t.encode += e,
			}
		}
	}
}

fn domain_from_url(value: &str, fallback: &str) -> String {
	reqwest::Url::parse(value)
		.ok()
		.and_then(|url| url.host_str().map(str::to_owned))
		.map(|host| {
			let host = host.trim_end_matches('.').to_ascii_lowercase();
			let address = host.trim_start_matches('[').trim_end_matches(']');
			if address.parse::<IpAddr>().is_ok() {
				"ip".to_owned()
			} else {
				host
			}
		})
		.filter(|host| !host.is_empty())
		.unwrap_or_else(|| fallback.to_owned())
}

fn caller_domain(headers: &HeaderMap) -> String {
	let value = if let Some(origin) = headers.get(axum::http::header::ORIGIN) {
		origin.to_str().ok()
	} else {
		headers
			.get(axum::http::header::REFERER)
			.and_then(|referer| referer.to_str().ok())
	};
	value
		.map(|value| domain_from_url(value, "unknown"))
		.unwrap_or_else(|| "unknown".to_owned())
}

/// アクセスログ用に、消費(move)される前の RequestParams から必要な値だけ控えておく。
struct ReqSummary {
	path: String,
	url: String,
	caller_domain: String,
	target_domain: String,
	final_target_domain: String,
	request_uri_hash: String,
	cache_key_hash: String,
	is_static_path: bool,
	is_static: bool,
	emoji: bool,
	avatar: bool,
	preview: bool,
	badge: bool,
	fallback: bool,
}
impl ReqSummary {
	fn new(
		q: &RequestParams,
		uri: &axum::http::Uri,
		headers: &HeaderMap,
		cache_key: &CacheKey,
	) -> Self {
		let path = uri.path().to_owned();
		let target_domain = domain_from_url(&q.url, "invalid");
		Self {
			is_static_path: path == "/static.webp",
			path,
			url: q.url.clone(),
			caller_domain: caller_domain(headers),
			final_target_domain: target_domain.clone(),
			target_domain,
			request_uri_hash: cache::fingerprint_bytes(uri.to_string().as_bytes()),
			cache_key_hash: cache_key.fingerprint(),
			is_static: q.r#static.is_some(),
			emoji: q.emoji.is_some(),
			avatar: q.avatar.is_some(),
			preview: q.preview.is_some(),
			badge: q.badge.is_some(),
			fallback: q.fallback.is_some(),
		}
	}
}
/// reqwest::Error を分類し、`"category:detail"` 形式の文字列を返す。
/// カテゴリ: connect / timeout / dns / reset / body / other
fn record_connect_success(
	breaker: &Option<Arc<connect_breaker::ConnectBreaker>>,
	host: &Option<String>,
	stats: &GlobalStats,
) {
	let (Some(breaker), Some(host)) = (breaker, host) else {
		return;
	};
	if let Some(closed) = breaker.record_success(host) {
		tracing::warn!(
			host,
			blocked_secs = closed.blocked_for.as_secs(),
			open_count = closed.open_count,
			"connect breaker closed"
		);
		stats.observe_connect_breaker("closed");
	}
}

/// Records a connection-phase failure and returns whether the breaker is now open.
fn record_connect_failure(
	breaker: &Option<Arc<connect_breaker::ConnectBreaker>>,
	host: &Option<String>,
	stats: &GlobalStats,
) -> bool {
	let (Some(breaker), Some(host)) = (breaker, host) else {
		return false;
	};
	match breaker.record_failure(host) {
		connect_breaker::FailureOutcome::Counted => false,
		connect_breaker::FailureOutcome::AlreadyOpen => true,
		connect_breaker::FailureOutcome::Opened(period) => {
			tracing::warn!(host, open_secs = period.as_secs(), "connect breaker opened");
			stats.observe_connect_breaker("opened");
			true
		}
	}
}

fn classify_reqwest_error(e: &reqwest::Error) -> String {
	// io::Error を source チェーンから探す
	let io_kind = {
		let mut source: Option<&(dyn std::error::Error + 'static)> = e.source();
		let mut found = None;
		while let Some(s) = source {
			if let Some(io) = s.downcast_ref::<std::io::Error>() {
				found = Some(io.kind());
				break;
			}
			source = s.source();
		}
		found
	};
	let detail = io_kind.map(|k| format!("{:?}", k)).unwrap_or_default();

	let category = if e.is_timeout() {
		"timeout"
	} else if e.is_connect() {
		match io_kind {
			Some(std::io::ErrorKind::ConnectionReset) => "reset",
			_ => "connect",
		}
	} else if e.is_body() {
		match io_kind {
			Some(std::io::ErrorKind::ConnectionReset) => "reset",
			_ => "body",
		}
	} else {
		// DNS解決失敗は reqwest では is_connect() に分類されることが多いが
		// source文字列で判別する
		let msg = format!("{}", e);
		if msg.contains("dns error") || msg.contains("resolve") || msg.contains("lookup") {
			"dns"
		} else {
			"other"
		}
	};

	if detail.is_empty() {
		category.to_owned()
	} else {
		format!("{}:{}", category, detail)
	}
}

fn classify_deadline_fallback_send_error(e: &reqwest::Error) -> &'static str {
	if e.is_connect() && e.is_timeout() {
		"connect_timeout"
	} else if e.is_timeout() {
		"request_deadline_exceeded"
	} else if e.is_body() {
		"body_error"
	} else {
		"response_other"
	}
}

/// 1リクエスト1行のサマリを出力する。正常かつ高速(slow_log_ms未満)なら DEBUG に落とす。
fn emit_summary(
	cfg: &ConfigFile,
	s: &ReqSummary,
	t: &PhaseTimings,
	status: u16,
	has_error: bool,
	error_detail: Option<&str>,
	stats: &GlobalStats,
) {
	if let Some(metrics) = &stats.otlp {
		metrics.record_phases(t, s.is_static_path);
		metrics.record_outcome(t, status, has_error, error_detail);
		metrics.record_domains(
			&s.caller_domain,
			&s.target_domain,
			status >= 400 || has_error,
		);
	}
	let is_error = status >= 400 || has_error;
	stats.requests.fetch_add(1, Ordering::Relaxed);
	stats.observe_request(t, s.is_static_path);
	if is_error {
		stats.errors.fetch_add(1, Ordering::Relaxed);
		if has_error {
			stats.inc_proxy_error(t, error_detail);
		}
	}
	match t.cache_result {
		Some(CacheResult::Hit | CacheResult::Joined) => {
			stats.cache_hits.fetch_add(1, Ordering::Relaxed);
		}
		Some(CacheResult::Miss) => {
			stats.cache_misses.fetch_add(1, Ordering::Relaxed);
		}
		Some(CacheResult::Evicted) => {
			stats.cache_misses.fetch_add(1, Ordering::Relaxed);
		}
		Some(CacheResult::Stale) => {
			stats.cache_stale_served.fetch_add(1, Ordering::Relaxed);
		}
		_ => {}
	}
	// fetch_err カウンタ
	if let Some(ref fe) = t.fetch_err {
		let cat = fe.split(':').next().unwrap_or("other");
		stats.inc_ferr(cat);
	}
	// retry_saved: リトライを実行し最終的にステータス200で応答できた数
	if t.retried && status == 200 {
		stats.retry_saved.fetch_add(1, Ordering::Relaxed);
	}
	let check_ms = t.check.as_millis() as u64;
	let wait_ms = t.wait.as_millis() as u64;
	let dl_wait_ms = t.dl_wait.as_millis() as u64;
	let cpu_wait_ms = t.cpu_wait.as_millis() as u64;
	let ttfb_ms = t.ttfb.as_millis() as u64;
	let body_ms = t.body.as_millis() as u64;
	let decode_ms = t.decode.as_millis() as u64;
	let encode_ms = t.encode.as_millis() as u64;
	let total_ms = check_ms + wait_ms + ttfb_ms + body_ms + decode_ms + encode_ms;
	let mut params = String::new();
	if s.is_static {
		params.push_str("static,");
	}
	if s.emoji {
		params.push_str("emoji,");
	}
	if s.avatar {
		params.push_str("avatar,");
	}
	if s.preview {
		params.push_str("preview,");
	}
	if s.badge {
		params.push_str("badge,");
	}
	if s.fallback {
		params.push_str("fallback,");
	}
	let dns_str = t
		.dns_hit
		.map(|d| d.to_string())
		.unwrap_or_else(|| "-".to_owned());
	let cache_str = t
		.cache_result
		.map(|c| c.to_string())
		.unwrap_or_else(|| "-".to_owned());
	let fetch_err_str = t.fetch_err.as_deref().unwrap_or("-");
	let http_str = t.http_version.unwrap_or("-");
	let fast = !is_error && !s.is_static_path && total_ms < cfg.slow_log_ms;
	if fast {
		tracing::debug!(
			path=%s.path,url=%s.url,caller_domain=%s.caller_domain,
			target_domain=%s.target_domain,final_target_domain=%s.final_target_domain,
			request_uri_hash=%s.request_uri_hash,
			cache_key_hash=%s.cache_key_hash,params=%params,dns_hit=%dns_str,cache=%cache_str,
			passthrough=t.passthrough,fetch_err=%fetch_err_str,retried=t.retried,
			http=%http_str,dns_v4=t.dns_v4,dns_v6=t.dns_v6,
			check_ms,wait_ms,dl_wait_ms,cpu_wait_ms,ttfb_ms,body_ms,decode_ms,encode_ms,
			status=status as u64,error=is_error,anim=t.anim,
			anim_frames=t.anim_frames as u64,
			anim_in=t.anim_in_bytes as u64,anim_out=t.anim_out_bytes as u64,
			"request"
		);
	} else {
		tracing::info!(
			path=%s.path,url=%s.url,caller_domain=%s.caller_domain,
			target_domain=%s.target_domain,final_target_domain=%s.final_target_domain,
			request_uri_hash=%s.request_uri_hash,
			cache_key_hash=%s.cache_key_hash,params=%params,dns_hit=%dns_str,cache=%cache_str,
			passthrough=t.passthrough,fetch_err=%fetch_err_str,retried=t.retried,
			http=%http_str,dns_v4=t.dns_v4,dns_v6=t.dns_v6,
			check_ms,wait_ms,dl_wait_ms,cpu_wait_ms,ttfb_ms,body_ms,decode_ms,encode_ms,
			status=status as u64,error=is_error,anim=t.anim,
			anim_frames=t.anim_frames as u64,
			anim_in=t.anim_in_bytes as u64,anim_out=t.anim_out_bytes as u64,
			"request"
		);
	}
}
enum StaleRescue {
	Transformed(cache::CacheEntry),
	Source(source_cache::SourceEntry),
}

fn select_stale_rescue(
	response_cache: &ResponseCache,
	cache_key: &CacheKey,
	stale_source: &mut Option<source_cache::SourceEntry>,
) -> Option<StaleRescue> {
	response_cache
		.get_stale(cache_key)
		.map(StaleRescue::Transformed)
		.or_else(|| stale_source.take().map(StaleRescue::Source))
}

/// staleキャッシュエントリからレスポンスを構築する。
fn build_stale_response(
	cached: &cache::CacheEntry,
	config: &ConfigFile,
	timings: &Arc<Mutex<PhaseTimings>>,
) -> axum::response::Response {
	if let Ok(mut t) = timings.lock() {
		t.cache_result = Some(CacheResult::Stale);
	}
	let mut headers = HeaderMap::new();
	if let Some(ct) = &cached.content_type {
		if let Ok(v) = ct.parse() {
			headers.append("Content-Type", v);
		}
	}
	if let Some(cd) = &cached.content_disposition {
		if let Ok(v) = cd.parse() {
			headers.append("Content-Disposition", v);
		}
	}
	headers.append("Cache-Control", "max-age=300".parse().unwrap());
	headers.append("X-Proxy-Stale", "1".parse().unwrap());
	headers.append("X-Content-Type-Options", "nosniff".parse().unwrap());
	headers.append(
		"Vary",
		if config.encode_avif {
			"Accept,Range".parse().unwrap()
		} else {
			"Range".parse().unwrap()
		},
	);
	for line in config.append_headers.iter() {
		if let Some(idx) = line.find(':') {
			if idx + 1 >= line.len() {
				continue;
			}
			if let Ok(k) = axum::http::HeaderName::from_str(&line[0..idx]) {
				if let Ok(v) = line[idx + 1..].parse() {
					headers.append(k, v);
				}
			}
		}
	}
	(axum::http::StatusCode::OK, headers, cached.body.clone()).into_response()
}

fn build_negative_response(
	status: u16,
	params: &RequestParams,
	config: &ConfigFile,
	dummy_img: &Arc<Vec<u8>>,
) -> axum::response::Response {
	let mut headers = HeaderMap::new();
	if let Ok(value) = params.url.parse() {
		headers.append("X-Remote-Url", value);
	}
	headers.append("X-Proxy-Error", format!("status:{status}").parse().unwrap());
	headers.append("Cache-Control", "no-store".parse().unwrap());
	headers.append("X-Content-Type-Options", "nosniff".parse().unwrap());
	headers.append(
		"Vary",
		if config.encode_avif {
			"Accept,Range".parse().unwrap()
		} else {
			"Range".parse().unwrap()
		},
	);
	for line in &config.append_headers {
		if let Some(idx) = line.find(':') {
			if idx + 1 < line.len() {
				if let Ok(name) = axum::http::HeaderName::from_str(&line[..idx]) {
					if let Ok(value) = line[idx + 1..].parse() {
						headers.append(name, value);
					}
				}
			}
		}
	}
	if params.fallback.is_some() {
		headers.append("Content-Type", "image/png".parse().unwrap());
		(axum::http::StatusCode::OK, headers, (**dummy_img).clone()).into_response()
	} else {
		let status =
			axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
		(status, headers).into_response()
	}
}
struct ActiveRequestGuard {
	metrics: Arc<OtlpMetrics>,
	started: Instant,
}
impl ActiveRequestGuard {
	fn new(metrics: Arc<OtlpMetrics>) -> Self {
		metrics.requests_active.add(1, &[]);
		Self {
			metrics,
			started: Instant::now(),
		}
	}
	fn record_completion(&self, status: u16, has_error: bool) {
		self.metrics
			.record_completion(status, has_error, self.started.elapsed());
	}
}
impl Drop for ActiveRequestGuard {
	fn drop(&mut self) {
		self.metrics.requests_active.add(-1, &[]);
	}
}

async fn get_file(
	path: Option<axum::extract::Path<String>>,
	original_uri: axum::extract::OriginalUri,
	client_headers: axum::http::HeaderMap,
	state: AppState,
	query: axum::extract::Query<RequestParams>,
) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response> {
	let active_request = state.10.otlp.clone().map(ActiveRequestGuard::new);
	let result = get_file_inner(path, original_uri, client_headers, state, query).await;
	if let Some(active_request) = &active_request {
		let (status, has_error) = match &result {
			Ok((status, headers, _)) => (status.as_u16(), headers.contains_key("X-Proxy-Error")),
			Err(response) => (
				response.status().as_u16(),
				response.headers().contains_key("X-Proxy-Error"),
			),
		};
		active_request.record_completion(status, has_error);
	}
	result
}

async fn get_file_inner(
	_path: Option<axum::extract::Path<String>>,
	axum::extract::OriginalUri(original_uri): axum::extract::OriginalUri,
	client_headers: axum::http::HeaderMap,
	(
		client,
		config,
		dummy_img,
		fontdb,
		encode_semaphore,
		network_policy,
		dns_cache,
		response_cache,
		download_semaphore,
		buffer_budget,
		global_stats,
		host_throttle,
		negative_cache,
		source_cache,
		connect_breaker,
	): AppState,
	axum::extract::Query(q): axum::extract::Query<RequestParams>,
) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response> {
	let request_started = Instant::now();
	let timings = Arc::new(Mutex::new(PhaseTimings::default()));

	// Range リクエストはキャッシュ対象外
	let has_range = client_headers.contains_key("Range");

	// avif 判定(キャッシュキー生成にも使う)
	let mut is_accept_avif = false;
	if config.encode_avif {
		if let Some(accept) = client_headers.get("Accept") {
			if let Ok(accept) = std::str::from_utf8(accept.as_bytes()) {
				for e in accept.split(",") {
					if e.trim() == "image/avif" {
						is_accept_avif = true;
					}
				}
			}
		}
	}

	let cache_key = CacheKey {
		url: q.url.clone(),
		is_static: q.r#static.is_some(),
		emoji: q.emoji.is_some(),
		avatar: q.avatar.is_some(),
		preview: q.preview.is_some(),
		badge: q.badge.is_some(),
		accept_avif: is_accept_avif,
	};
	let mut summary = ReqSummary::new(&q, &original_uri, &client_headers, &cache_key);

	// --- キャッシュヒット ---
	if !has_range {
		if let Some(cached) = response_cache.get(&cache_key) {
			if let Ok(mut t) = timings.lock() {
				t.cache_result = Some(CacheResult::Hit);
			}
			let mut headers = HeaderMap::new();
			headers.append("X-Content-Type-Options", "nosniff".parse().unwrap());
			if let Some(ct) = &cached.content_type {
				if let Ok(v) = ct.parse() {
					headers.append("Content-Type", v);
				}
			}
			if let Some(cd) = &cached.content_disposition {
				if let Ok(v) = cd.parse() {
					headers.append("Content-Disposition", v);
				}
			}
			if let Some(cc) = &cached.cache_control {
				if let Ok(v) = cc.parse() {
					headers.append("Cache-Control", v);
				}
			}
			headers.append(
				"Vary",
				if config.encode_avif {
					"Accept,Range".parse().unwrap()
				} else {
					"Range".parse().unwrap()
				},
			);
			for line in config.append_headers.iter() {
				if let Some(idx) = line.find(":") {
					if idx + 1 >= line.len() {
						continue;
					}
					if let Ok(k) = axum::http::HeaderName::from_str(&line[0..idx]) {
						if let Ok(v) = line[idx + 1..].parse() {
							headers.append(k, v);
						}
					}
				}
			}
			if let Ok(t) = timings.lock() {
				emit_summary(
					&config,
					&summary,
					&t,
					cached.status,
					false,
					None,
					&global_stats,
				);
			}
			let status = axum::http::StatusCode::from_u16(cached.status)
				.unwrap_or(axum::http::StatusCode::OK);
			return Err((status, headers, cached.body).into_response());
		}
	}

	// --- singleflight: 合流 ---
	if !has_range {
		if let Some(mut rx) = response_cache.try_join(&cache_key) {
			if let Ok(mut t) = timings.lock() {
				t.cache_result = Some(CacheResult::Joined);
			}
			match rx.recv().await {
				Ok(Some(cached)) => {
					let mut headers = HeaderMap::new();
					headers.append("X-Content-Type-Options", "nosniff".parse().unwrap());
					if let Some(ct) = &cached.content_type {
						if let Ok(v) = ct.parse() {
							headers.append("Content-Type", v);
						}
					}
					if let Some(cd) = &cached.content_disposition {
						if let Ok(v) = cd.parse() {
							headers.append("Content-Disposition", v);
						}
					}
					if let Some(cc) = &cached.cache_control {
						if let Ok(v) = cc.parse() {
							headers.append("Cache-Control", v);
						}
					}
					headers.append(
						"Vary",
						if config.encode_avif {
							"Accept,Range".parse().unwrap()
						} else {
							"Range".parse().unwrap()
						},
					);
					for line in config.append_headers.iter() {
						if let Some(idx) = line.find(":") {
							if idx + 1 >= line.len() {
								continue;
							}
							if let Ok(k) = axum::http::HeaderName::from_str(&line[0..idx]) {
								if let Ok(v) = line[idx + 1..].parse() {
									headers.append(k, v);
								}
							}
						}
					}
					if let Ok(t) = timings.lock() {
						emit_summary(
							&config,
							&summary,
							&t,
							cached.status,
							false,
							None,
							&global_stats,
						);
					}
					let status = axum::http::StatusCode::from_u16(cached.status)
						.unwrap_or(axum::http::StatusCode::OK);
					return Err((status, headers, cached.body).into_response());
				}
				_ => {
					// 元処理が失敗 → staleがあればそれを返す、なければフォールスルーして自分で処理
					if let Some(stale) = response_cache.get_stale(&cache_key) {
						let resp = build_stale_response(&stale, &config, &timings);
						if let Ok(t) = timings.lock() {
							emit_summary(&config, &summary, &t, 200, false, None, &global_stats);
						}
						return Err(resp);
					}
				}
			}
		}
	}

	// --- singleflight: 処理開始を登録 ---
	let mut flight_guard = if !has_range {
		response_cache.start_flight(cache_key.clone())
	} else {
		None
	};

	let was_capacity_evicted = !has_range && response_cache.was_capacity_evicted(&cache_key);
	if let Ok(mut t) = timings.lock() {
		if t.cache_result.is_none() {
			t.cache_result = Some(if has_range {
				CacheResult::Bypass
			} else {
				CacheResult::Miss
			});
		}
	}

	let mut headers = HeaderMap::new();
	if let Ok(url) = q.url.parse() {
		headers.append("X-Remote-Url", url);
	}
	headers.append(
		"Vary",
		if config.encode_avif {
			"Accept,Range".parse().unwrap()
		} else {
			"Range".parse().unwrap()
		},
	);
	let source_transform_context = SourceTransformContext {
		is_accept_avif,
		headers: headers.clone(),
		parms: q.clone(),
		config: config.clone(),
		dummy_img: dummy_img.clone(),
		fontdb: fontdb.clone(),
		encode_semaphore: encode_semaphore.clone(),
		buffer_budget: buffer_budget.clone(),
		timings: timings.clone(),
		response_cache: response_cache.clone(),
		cache_key: cache_key.clone(),
		is_static_path: summary.is_static_path,
		global_stats: global_stats.clone(),
	};
	let mut stale_source = None;
	if !has_range {
		if let Some(cache) = &source_cache {
			match cache.get(&q.url).await {
				Ok(Some(source_cache::SourceLookup::Fresh(entry))) => {
					global_stats.record_source_cache_request("fresh");
					return transform_source_entry(
						&source_transform_context,
						entry,
						&response_cache,
						&cache_key,
						&mut flight_guard,
						&summary,
						None,
					)
					.await;
				}
				Ok(Some(source_cache::SourceLookup::Stale(entry))) => {
					global_stats.record_source_cache_request("stale");
					stale_source = Some(entry);
				}
				Ok(None) => global_stats.record_source_cache_request("miss"),
				Err(error) => {
					global_stats.record_source_cache_request("error");
					tracing::warn!(url = %q.url, %error, "source cacheの読込みに失敗");
				}
			}
		}
	}
	let check_start = Instant::now();
	match check_url(&network_policy, &dns_cache, &q.url).await {
		Ok((hit, v4_count, v6_count)) => {
			if let Ok(mut t) = timings.lock() {
				t.check = check_start.elapsed();
				t.dns_hit = Some(hit);
				t.dns_v4 = v4_count;
				t.dns_v6 = v6_count;
			}
		}
		Err(error) => {
			if let Ok(mut t) = timings.lock() {
				t.check = check_start.elapsed();
				if error.is_resolve_failed() {
					t.fetch_err = Some(format!(
						"dns:{}",
						error.detail().chars().take(60).collect::<String>()
					));
				}
			}
			headers.append(
				"X-Proxy-Error",
				reqwest::header::HeaderValue::from_static(error.as_header()),
			);
			// stale-if-error: DNS失敗(ポリシー拒否以外)ならstaleを試みる
			if error.is_resolve_failed() && !has_range {
				if let Some(stale) = response_cache.get_stale(&cache_key) {
					let resp = build_stale_response(&stale, &config, &timings);
					if let Ok(t) = timings.lock() {
						emit_summary(&config, &summary, &t, 200, true, None, &global_stats);
					}
					return Err(resp);
				}
				if let Some(entry) = stale_source.take() {
					return transform_source_entry(
						&source_transform_context,
						entry,
						&response_cache,
						&cache_key,
						&mut flight_guard,
						&summary,
						Some("dns"),
					)
					.await;
				}
			}
			let is_fallback = q.fallback.is_some();
			if let Ok(t) = timings.lock() {
				emit_summary(
					&config,
					&summary,
					&t,
					if is_fallback { 200 } else { 400 },
					true,
					Some(error.detail()),
					&global_stats,
				);
			}
			if is_fallback {
				headers.append("Cache-Control", "no-store".parse().unwrap());
				headers.append("Content-Type", "image/png".parse().unwrap());
				return Err(
					(axum::http::StatusCode::OK, headers, (*dummy_img).clone()).into_response()
				);
			}
			headers.append("Cache-Control", "no-store".parse().unwrap());
			return Err((axum::http::StatusCode::BAD_REQUEST, headers).into_response());
		}
	};
	let negative_key = reqwest::Url::parse(&q.url)
		.map(|url| url.to_string())
		.unwrap_or_else(|_| q.url.clone());
	if !has_range {
		if let Some(entry) = negative_cache.get(&negative_key) {
			if let Ok(mut t) = timings.lock() {
				t.cache_result = Some(CacheResult::Negative);
			}
			let response = build_negative_response(entry.status, &q, &config, &dummy_img);
			if let Ok(t) = timings.lock() {
				emit_summary(
					&config,
					&summary,
					&t,
					response.status().as_u16(),
					true,
					Some(if entry.status == 404 {
						"status:404"
					} else {
						"status:410"
					}),
					&global_stats,
				);
			}
			return Err(response);
		}
	}

	// --- ダウンロードpermit取得(取得順序: DL permit → バイト予算 → CPU permit) ---
	let wait_start = Instant::now();
	let dl_permit = match tokio::time::timeout(
		RESOURCE_WAIT_TIMEOUT,
		download_semaphore.clone().acquire_owned(),
	)
	.await
	{
		Ok(Ok(permit)) => permit,
		_ => {
			if let Ok(mut t) = timings.lock() {
				let elapsed = wait_start.elapsed();
				t.wait += elapsed;
				t.dl_wait += elapsed;
			}
			let mut h = HeaderMap::new();
			h.append("X-Proxy-Error", "DownloadSemaphoreError".parse().unwrap());
			if let Ok(t) = timings.lock() {
				emit_summary(
					&config,
					&summary,
					&t,
					503,
					true,
					Some("DownloadSemaphoreError"),
					&global_stats,
				);
			}
			return Err((axum::http::StatusCode::SERVICE_UNAVAILABLE, h).into_response());
		}
	};
	global_stats.observe_dl_active(
		config.max_concurrent_downloads - download_semaphore.available_permits(),
	);
	if let Ok(mut t) = timings.lock() {
		let elapsed = wait_start.elapsed();
		t.wait += elapsed;
		t.dl_wait += elapsed;
	}
	let send_start = Instant::now();
	// Direct fetches are revalidated by ValidatingResolver at connection time.
	// With config.proxy, the proxy resolves the target, so only the URL pre-check
	// applies and DNS-rebinding TOCTOU remains possible.
	const MAX_REDIRECTS: u8 = 5;
	let mut current_url = match reqwest::Url::from_str(&q.url) {
		Ok(url) => url,
		Err(error) => {
			tracing::warn!(url = ?q.url, %error, "URL parsing failed after validation");
			headers.append("X-Proxy-Error", "InvalidUrl".parse().unwrap());
			return Err((axum::http::StatusCode::BAD_REQUEST, headers).into_response());
		}
	};
	let mut redirects = 0;
	let mut forward_range = has_range;
	let mut partial_image_response = None;
	let mut throttle_wait_total = Duration::ZERO;
	let mut upstream_429_retries = 0_u8;
	let mut upstream_429_rescue = Upstream429RescueGuard::new(global_stats.clone());
	let mut upstream_429_retry_succeeded = false;
	let mut deadline_fallback_response_pending = false;
	// The current send goes out without a send slot because its wait budget ran out.
	let mut fail_open_send;
	// This request has already been sent once that way.
	let mut failed_open = false;
	let resp = loop {
		fail_open_send = false;
		let breaker_host = connect_breaker
			.as_ref()
			.and(current_url.host_str())
			.map(str::to_ascii_lowercase);
		if let (Some(breaker), Some(host)) = (&connect_breaker, &breaker_host) {
			match breaker.check(host) {
				connect_breaker::BreakerDecision::Allow => {}
				connect_breaker::BreakerDecision::Probe => {
					global_stats.observe_connect_breaker("probe");
				}
				connect_breaker::BreakerDecision::Open(retry_after) => {
					// The host has not accepted connections recently: fail now instead of
					// waiting for the connect timeout.
					global_stats.observe_connect_breaker("blocked");
					if let Ok(mut t) = timings.lock() {
						t.fetch_err = Some("breaker:open".to_owned());
					}
					headers.append("X-Proxy-Error", "UpstreamUnavailable".parse().unwrap());
					if !has_range {
						if let Some(stale) = response_cache.get_stale(&cache_key) {
							let resp = build_stale_response(&stale, &config, &timings);
							if let Ok(t) = timings.lock() {
								emit_summary(&config, &summary, &t, 200, true, None, &global_stats);
							}
							return Err(resp);
						}
						if let Some(entry) = stale_source.take() {
							return transform_source_entry(
								&source_transform_context,
								entry,
								&response_cache,
								&cache_key,
								&mut flight_guard,
								&summary,
								Some("network"),
							)
							.await;
						}
					}
					let is_fallback = q.fallback.is_some();
					if let Ok(t) = timings.lock() {
						emit_summary(
							&config,
							&summary,
							&t,
							if is_fallback { 200 } else { 400 },
							true,
							Some("breaker:open"),
							&global_stats,
						);
					}
					headers.append("Cache-Control", "no-store".parse().unwrap());
					headers.append("Retry-After", response_retry_after(retry_after));
					if is_fallback {
						headers.append("Content-Type", "image/png".parse().unwrap());
						return Err((axum::http::StatusCode::OK, headers, (*dummy_img).clone())
							.into_response());
					}
					return Err((axum::http::StatusCode::BAD_REQUEST, headers).into_response());
				}
			}
		}
		let mut throttle_permit = if let Some(throttle) = &host_throttle {
			let metric_host = throttle.metric_host(&current_url);
			let stale_available =
				!has_range && (stale_source.is_some() || response_cache.has_stale(&cache_key));
			let mut result = throttle
				.acquire_preferring_stale(
					&current_url,
					throttle_wait_budget(&config, request_started),
					stale_available,
				)
				.await;
			global_stats.observe_host_throttle(&result, &metric_host);
			if let Some(permit) = result.as_ref().ok().filter(|permit| permit.prefer_stale) {
				let shadow_decision = permit.shadow_decision;
				if let Some(stale) = response_cache.get_stale(&cache_key) {
					upstream_429_rescue.complete("stale");
					let resp = build_stale_response(&stale, &config, &timings);
					if let Ok(t) = timings.lock() {
						emit_summary(&config, &summary, &t, 200, false, None, &global_stats);
					}
					return Err(resp);
				}
				if let Some(entry) = stale_source.take() {
					upstream_429_rescue.complete("stale");
					return transform_source_entry(
						&source_transform_context,
						entry,
						&response_cache,
						&cache_key,
						&mut flight_guard,
						&summary,
						None,
					)
					.await;
				}
				result = throttle
					.acquire_for_recovery(
						&current_url,
						throttle_wait_budget(&config, request_started),
						shadow_decision,
					)
					.await;
				global_stats.observe_host_throttle(&result, &metric_host);
			}
			match result {
				Ok(permit) => Some(permit),
				Err(rejection) => {
					throttle_wait_total += rejection.waited;
					if let Ok(mut t) = timings.lock() {
						t.wait += rejection.waited;
					}
					if !has_range {
						if let Some(stale) = response_cache.get_stale(&cache_key) {
							upstream_429_rescue.complete("stale");
							let resp = build_stale_response(&stale, &config, &timings);
							if let Ok(t) = timings.lock() {
								emit_summary(&config, &summary, &t, 200, true, None, &global_stats);
							}
							return Err(resp);
						}
						if let Some(entry) = stale_source.take() {
							upstream_429_rescue.complete("stale");
							return transform_source_entry(
								&source_transform_context,
								entry,
								&response_cache,
								&cache_key,
								&mut flight_guard,
								&summary,
								Some("throttle"),
							)
							.await;
						}
					}
					let recovery = throttle
						.acquire_for_recovery(
							&current_url,
							throttle_wait_budget(&config, request_started),
							rejection.shadow_decision,
						)
						.await;
					global_stats.observe_host_throttle(&recovery, &metric_host);
					match recovery {
						Ok(permit) => Some(permit),
						Err(final_rejection) => {
							throttle_wait_total += final_rejection.waited;
							if let Ok(mut t) = timings.lock() {
								t.wait += final_rejection.waited;
							}
							if !has_range {
								if let Some(stale) = response_cache.get_stale(&cache_key) {
									upstream_429_rescue.complete("stale");
									let resp = build_stale_response(&stale, &config, &timings);
									if let Ok(t) = timings.lock() {
										emit_summary(
											&config,
											&summary,
											&t,
											200,
											true,
											None,
											&global_stats,
										);
									}
									return Err(resp);
								}
								if let Some(entry) = stale_source.take() {
									return transform_source_entry(
										&source_transform_context,
										entry,
										&response_cache,
										&cache_key,
										&mut flight_guard,
										&summary,
										Some("throttle"),
									)
									.await;
								}
							}
							let fallback_context = if upstream_429_rescue.pending {
								DeadlineFallbackContext::Upstream429Retry
							} else {
								DeadlineFallbackContext::Initial
							};
							let fallback = throttle
								.acquire_for_deadline_fallback(
									&current_url,
									throttle_deadline_fallback_budget(&config, request_started),
									final_rejection.shadow_decision,
								)
								.await;
							let fail_open = record_deadline_fallback(
								throttle,
								&current_url,
								&metric_host,
								&global_stats,
								fallback_context,
								&fallback,
								failed_open,
							)
							.await;
							global_stats.observe_host_throttle(&fallback, &metric_host);
							match fallback {
								Ok(permit) => Some(permit),
								Err(fallback_rejection) if fail_open => {
									throttle_wait_total += fallback_rejection.waited;
									if let Ok(mut t) = timings.lock() {
										t.wait += fallback_rejection.waited;
									}
									fail_open_send = true;
									failed_open = true;
									None
								}
								Err(fallback_rejection) => {
									throttle_wait_total += fallback_rejection.waited;
									let (fetch_error, summary_error) = match fallback_context {
										DeadlineFallbackContext::Upstream429Retry => (
											"throttle:429_retry_wait_timeout",
											"HostThrottle429RetryWaitTimeout",
										),
										_ => (
											"throttle:initial_wait_timeout",
											"HostThrottleInitialWaitTimeout",
										),
									};
									if let Ok(mut t) = timings.lock() {
										t.wait += fallback_rejection.waited;
										t.fetch_err = Some(fetch_error.to_owned());
									}
									headers.append(
										"X-Proxy-Error",
										"HostThrottleTimeout".parse().unwrap(),
									);
									headers.append(
										"Retry-After",
										response_retry_after(fallback_rejection.retry_after),
									);
									if let Ok(t) = timings.lock() {
										emit_summary(
											&config,
											&summary,
											&t,
											503,
											true,
											Some(summary_error),
											&global_stats,
										);
									}
									return Err((
										axum::http::StatusCode::SERVICE_UNAVAILABLE,
										headers,
									)
										.into_response());
								}
							}
						}
					}
				}
			}
		} else {
			None
		};
		let throttle_wait = throttle_permit
			.as_ref()
			.map(|permit| permit.waited)
			.unwrap_or_default();
		throttle_wait_total += throttle_wait;
		if let Ok(mut t) = timings.lock() {
			t.wait += throttle_wait;
		}
		let build_req = || {
			let req = client.get(current_url.as_str());
			let req = req.header("User-Agent", config.user_agent.clone());
			if forward_range {
				let range = client_headers.get("Range").expect("range header");
				req.header("Range", range.as_bytes())
			} else {
				req
			}
		};
		if was_capacity_evicted {
			if let Ok(mut t) = timings.lock() {
				t.cache_result = Some(CacheResult::Evicted);
			}
		}
		let resp = match build_req().send().await {
			Ok(resp) => {
				record_connect_success(&connect_breaker, &breaker_host, &global_stats);
				if let Ok(mut t) = timings.lock() {
					t.ttfb = send_start.elapsed().saturating_sub(throttle_wait_total);
				}
				resp
			}
			Err(e) if !forward_range && partial_image_response.is_some() => {
				tracing::warn!(url = %current_url, %e, "full image refetch failed; using original partial response");
				partial_image_response.take().unwrap()
			}
			Err(e) => {
				if throttle_permit
					.as_ref()
					.is_some_and(HostThrottlePermit::is_deadline_fallback)
				{
					global_stats.observe_deadline_fallback_terminal(
						classify_deadline_fallback_send_error(&e),
					);
				}
				drop(throttle_permit.take());
				let first_err = classify_reqwest_error(&e);
				let is_connect_phase = e.is_connect() || e.is_timeout();
				// 失敗はリクエスト単位で1回だけ数える(再試行の失敗は数えない)。
				// 接続できないホストと判定された場合は再試行しない
				let breaker_open = is_connect_phase
					&& record_connect_failure(&connect_breaker, &breaker_host, &global_stats);
				// 接続段階の失敗かつRangeリクエスト以外かつ残り時間がある場合のみ1回リトライ
				let remaining_ms = config
					.timeout
					.saturating_sub(send_start.elapsed().as_millis() as u64);
				if is_connect_phase
					&& !breaker_open
					&& !has_range
					&& remaining_ms > config.fetch_retry_delay_ms
				{
					global_stats.retry_attempts.fetch_add(1, Ordering::Relaxed);
					if let Some(metrics) = &global_stats.otlp {
						metrics.fetch_retry_attempts.add(1, &[]);
					}
					tokio::time::sleep(Duration::from_millis(config.fetch_retry_delay_ms)).await;
					if let Some(throttle) = &host_throttle {
						let metric_host = throttle.metric_host(&current_url);
						let result = throttle
							.acquire(&current_url, throttle_wait_budget(&config, request_started))
							.await;
						global_stats.observe_host_throttle(&result, &metric_host);
						throttle_permit = match result {
							Ok(permit) => Some(permit),
							Err(rejection) => {
								throttle_wait_total += rejection.waited;
								if let Ok(mut t) = timings.lock() {
									t.wait += rejection.waited;
								}
								if let Some(stale) = response_cache.get_stale(&cache_key) {
									upstream_429_rescue.complete("stale");
									let resp = build_stale_response(&stale, &config, &timings);
									if let Ok(t) = timings.lock() {
										emit_summary(
											&config,
											&summary,
											&t,
											200,
											true,
											None,
											&global_stats,
										);
									}
									return Err(resp);
								}
								if let Some(entry) = stale_source.take() {
									upstream_429_rescue.complete("stale");
									return transform_source_entry(
										&source_transform_context,
										entry,
										&response_cache,
										&cache_key,
										&mut flight_guard,
										&summary,
										Some("throttle"),
									)
									.await;
								}
								let recovery = throttle
									.acquire_for_recovery(
										&current_url,
										throttle_wait_budget(&config, request_started),
										rejection.shadow_decision,
									)
									.await;
								global_stats.observe_host_throttle(&recovery, &metric_host);
								match recovery {
									Ok(permit) => Some(permit),
									Err(final_rejection) => {
										throttle_wait_total += final_rejection.waited;
										if let Ok(mut t) = timings.lock() {
											t.wait += final_rejection.waited;
											t.retried = true;
										}
										if let Some(stale) = response_cache.get_stale(&cache_key) {
											upstream_429_rescue.complete("stale");
											let resp =
												build_stale_response(&stale, &config, &timings);
											if let Ok(t) = timings.lock() {
												emit_summary(
													&config,
													&summary,
													&t,
													200,
													true,
													None,
													&global_stats,
												);
											}
											return Err(resp);
										}
										let fallback = throttle
											.acquire_for_deadline_fallback(
												&current_url,
												throttle_deadline_fallback_budget(
													&config,
													request_started,
												),
												final_rejection.shadow_decision,
											)
											.await;
										let fail_open = record_deadline_fallback(
											throttle,
											&current_url,
											&metric_host,
											&global_stats,
											DeadlineFallbackContext::ConnectRetry,
											&fallback,
											failed_open,
										)
										.await;
										global_stats.observe_host_throttle(&fallback, &metric_host);
										match fallback {
											Ok(permit) => Some(permit),
											Err(fallback_rejection) if fail_open => {
												throttle_wait_total += fallback_rejection.waited;
												if let Ok(mut t) = timings.lock() {
													t.wait += fallback_rejection.waited;
													t.retried = true;
												}
												fail_open_send = true;
												failed_open = true;
												None
											}
											Err(fallback_rejection) => {
												throttle_wait_total += fallback_rejection.waited;
												if let Ok(mut t) = timings.lock() {
													t.wait += fallback_rejection.waited;
													t.fetch_err = Some(
														"throttle:connect_retry_wait_timeout"
															.to_owned(),
													);
													t.retried = true;
												}
												headers.append(
													"X-Proxy-Error",
													"HostThrottleTimeout".parse().unwrap(),
												);
												headers.append(
													"Retry-After",
													response_retry_after(
														fallback_rejection.retry_after,
													),
												);
												if let Ok(t) = timings.lock() {
													emit_summary(
														&config,
														&summary,
														&t,
														503,
														true,
														Some("HostThrottleConnectRetryWaitTimeout"),
														&global_stats,
													);
												}
												return Err((
													axum::http::StatusCode::SERVICE_UNAVAILABLE,
													headers,
												)
													.into_response());
											}
										}
									}
								}
							}
						};
					}
					let retry_throttle_wait = throttle_permit
						.as_ref()
						.map(|permit| permit.waited)
						.unwrap_or_default();
					throttle_wait_total += retry_throttle_wait;
					if let Ok(mut t) = timings.lock() {
						t.wait += retry_throttle_wait;
					}
					match build_req().send().await {
						Ok(resp) => {
							record_connect_success(&connect_breaker, &breaker_host, &global_stats);
							if let Ok(mut t) = timings.lock() {
								t.ttfb = send_start.elapsed().saturating_sub(throttle_wait_total);
								t.retried = true;
								t.fetch_retry_succeeded = true;
							}
							resp
						}
						Err(e2) => {
							if throttle_permit
								.as_ref()
								.is_some_and(HostThrottlePermit::is_deadline_fallback)
							{
								global_stats.observe_deadline_fallback_terminal(
									classify_deadline_fallback_send_error(&e2),
								);
							}
							let fetch_err = classify_reqwest_error(&e2);
							let is_fallback = q.fallback.is_some();
							if let Ok(mut t) = timings.lock() {
								t.ttfb = send_start.elapsed();
								t.fetch_err = Some(fetch_err.clone());
								t.retried = true;
							}
							headers.append("X-Proxy-Error", "FetchFailed".parse().unwrap());
							// stale-if-error
							if !has_range {
								if let Some(stale) = response_cache.get_stale(&cache_key) {
									let resp = build_stale_response(&stale, &config, &timings);
									if let Ok(t) = timings.lock() {
										emit_summary(
											&config,
											&summary,
											&t,
											200,
											true,
											None,
											&global_stats,
										);
									}
									return Err(resp);
								}
							}
							if let Ok(t) = timings.lock() {
								emit_summary(
									&config,
									&summary,
									&t,
									if is_fallback { 200 } else { 400 },
									true,
									Some(&fetch_err),
									&global_stats,
								);
							}
							if is_fallback {
								headers.append("Cache-Control", "no-store".parse().unwrap());
								headers.append("Content-Type", "image/png".parse().unwrap());
								return Err((
									axum::http::StatusCode::OK,
									headers,
									(*dummy_img).clone(),
								)
									.into_response());
							}
							headers.append("Cache-Control", "no-store".parse().unwrap());
							return Err(
								(axum::http::StatusCode::BAD_REQUEST, headers).into_response()
							);
						}
					}
				} else {
					// リトライ不可(接続段階以外 or 残り時間不足 or Rangeリクエスト)
					let is_fallback = q.fallback.is_some();
					if let Ok(mut t) = timings.lock() {
						t.ttfb = send_start.elapsed();
						t.fetch_err = Some(first_err.clone());
					}
					headers.append("X-Proxy-Error", "FetchFailed".parse().unwrap());
					// stale-if-error
					if !has_range {
						if let Some(stale) = response_cache.get_stale(&cache_key) {
							let resp = build_stale_response(&stale, &config, &timings);
							if let Ok(t) = timings.lock() {
								emit_summary(&config, &summary, &t, 200, true, None, &global_stats);
							}
							return Err(resp);
						}
						if let Some(entry) = stale_source.take() {
							return transform_source_entry(
								&source_transform_context,
								entry,
								&response_cache,
								&cache_key,
								&mut flight_guard,
								&summary,
								Some("network"),
							)
							.await;
						}
					}
					if let Ok(t) = timings.lock() {
						emit_summary(
							&config,
							&summary,
							&t,
							if is_fallback { 200 } else { 400 },
							true,
							Some(&first_err),
							&global_stats,
						);
					}
					if is_fallback {
						headers.append("Cache-Control", "no-store".parse().unwrap());
						headers.append("Content-Type", "image/png".parse().unwrap());
						return Err((axum::http::StatusCode::OK, headers, (*dummy_img).clone())
							.into_response());
					}
					headers.append("Cache-Control", "no-store".parse().unwrap());
					return Err((axum::http::StatusCode::BAD_REQUEST, headers).into_response());
				}
			}
		};
		if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && host_throttle.is_none() {
			log_upstream_429(&current_url, resp.headers());
		}
		if let Some(throttle) = &host_throttle {
			let was_throttled = throttle_permit
				.as_ref()
				.is_some_and(|permit| permit.throttled);
			let shadow_decision = throttle_permit
				.as_ref()
				.and_then(|permit| permit.shadow_decision);
			throttle
				.observe_response_with_shadow(
					&current_url,
					resp.status(),
					resp.headers(),
					was_throttled,
					shadow_decision,
				)
				.await;
			if fail_open_send {
				throttle
					.record_fail_open_response(&current_url, resp.status())
					.await;
			}
		}
		let used_deadline_fallback = throttle_permit
			.as_ref()
			.is_some_and(HostThrottlePermit::is_deadline_fallback);
		if used_deadline_fallback && !resp.status().is_success() {
			let result = if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
				"response_429"
			} else {
				"response_other"
			};
			global_stats.observe_deadline_fallback_terminal(result);
		}
		drop(throttle_permit.take());
		if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
			&& !forward_range
			&& upstream_429_retries == 0
		{
			upstream_429_rescue.start(host_throttle.as_ref().map_or_else(
				|| METRIC_HOST_OTHER.to_owned(),
				|throttle| throttle.metric_host(&current_url),
			));
			match select_stale_rescue(&response_cache, &cache_key, &mut stale_source) {
				Some(StaleRescue::Transformed(stale)) => {
					upstream_429_rescue.complete("stale");
					let stale_response = build_stale_response(&stale, &config, &timings);
					if let Ok(t) = timings.lock() {
						emit_summary(&config, &summary, &t, 200, true, None, &global_stats);
					}
					return Err(stale_response);
				}
				Some(StaleRescue::Source(entry)) => {
					upstream_429_rescue.complete("stale");
					return transform_source_entry(
						&source_transform_context,
						entry,
						&response_cache,
						&cache_key,
						&mut flight_guard,
						&summary,
						Some("429"),
					)
					.await;
				}
				None => {}
			}
			upstream_429_retries = 1;
			global_stats.retry_attempts.fetch_add(1, Ordering::Relaxed);
			if let Some(metrics) = &global_stats.otlp {
				metrics.fetch_retry_attempts.add(1, &[]);
			}
			if let Ok(mut t) = timings.lock() {
				t.retried = true;
			}
			if host_throttle.is_none() {
				let retry_after =
					parse_retry_after(resp.headers()).unwrap_or(HOST_THROTTLE_FALLBACK_COOLDOWN);
				if retry_after > throttle_wait_budget(&config, request_started) {
					break resp;
				}
				tokio::time::sleep(retry_after).await;
			}
			drop(resp);
			continue;
		}
		if upstream_429_retries > 0 && resp.status().is_success() {
			upstream_429_retry_succeeded = true;
			if let Ok(mut t) = timings.lock() {
				t.fetch_retry_succeeded = true;
			}
		}
		let is_image_response = resp
			.headers()
			.get(reqwest::header::CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.split(';').next())
			.is_some_and(|media_type| media_type.trim().to_ascii_lowercase().starts_with("image/"));
		if forward_range
			&& resp.status() == reqwest::StatusCode::PARTIAL_CONTENT
			&& is_image_response
		{
			if used_deadline_fallback {
				global_stats.observe_deadline_fallback_terminal("response_2xx");
			}
			forward_range = false;
			partial_image_response = Some(resp);
			continue;
		}
		if !resp.status().is_redirection() {
			deadline_fallback_response_pending =
				used_deadline_fallback && resp.status().is_success();
			break resp;
		}
		if redirects >= MAX_REDIRECTS {
			headers.append("X-Proxy-Error", "TooManyRedirects".parse().unwrap());
			if let Ok(t) = timings.lock() {
				emit_summary(
					&config,
					&summary,
					&t,
					502,
					true,
					Some("TooManyRedirects"),
					&global_stats,
				);
			}
			return Err((axum::http::StatusCode::BAD_GATEWAY, headers).into_response());
		}
		let Some(location) = resp
			.headers()
			.get(axum::http::header::LOCATION)
			.and_then(|value| value.to_str().ok())
		else {
			break resp;
		};
		let next_url = match current_url.join(location) {
			Ok(url) => url,
			Err(error) => {
				tracing::warn!(location, %error, "invalid redirect URL");
				if let Ok(t) = timings.lock() {
					emit_summary(
						&config,
						&summary,
						&t,
						if q.fallback.is_some() { 200 } else { 400 },
						true,
						Some("InvalidRedirect"),
						&global_stats,
					);
				}
				headers.append("X-Proxy-Error", "InvalidRedirect".parse().unwrap());
				headers.append("Cache-Control", "no-store".parse().unwrap());
				if q.fallback.is_some() {
					headers.append("Content-Type", "image/png".parse().unwrap());
					return Err(
						(axum::http::StatusCode::OK, headers, (*dummy_img).clone()).into_response()
					);
				}
				return Err((axum::http::StatusCode::BAD_REQUEST, headers).into_response());
			}
		};
		summary.final_target_domain = domain_from_url(next_url.as_str(), "invalid");
		const MAX_REDIRECT_DRAIN: usize = 64 * 1024;
		let mut stream = resp.bytes_stream();
		let mut drained = 0;
		while let Some(Ok(chunk)) = stream.next().await {
			drained += chunk.len();
			if drained >= MAX_REDIRECT_DRAIN {
				break;
			}
		}
		drop(stream);
		let check_start = Instant::now();
		match check_url(&network_policy, &dns_cache, next_url.as_str()).await {
			Ok((_hit, v4_count, v6_count)) => {
				if let Ok(mut t) = timings.lock() {
					t.check += check_start.elapsed();
					t.dns_v4 = t.dns_v4.saturating_add(v4_count);
					t.dns_v6 = t.dns_v6.saturating_add(v6_count);
				}
			}
			Err(error) => {
				if let Ok(mut t) = timings.lock() {
					t.check += check_start.elapsed();
					if error.is_resolve_failed() {
						t.fetch_err = Some(format!(
							"dns:{}",
							error.detail().chars().take(60).collect::<String>()
						));
					}
				}
				headers.append(
					"X-Proxy-Error",
					reqwest::header::HeaderValue::from_static(error.as_header()),
				);
				if error.is_resolve_failed() && !has_range {
					if let Some(stale) = response_cache.get_stale(&cache_key) {
						let response = build_stale_response(&stale, &config, &timings);
						if let Ok(t) = timings.lock() {
							emit_summary(&config, &summary, &t, 200, true, None, &global_stats);
						}
						return Err(response);
					}
					if let Some(entry) = stale_source.take() {
						return transform_source_entry(
							&source_transform_context,
							entry,
							&response_cache,
							&cache_key,
							&mut flight_guard,
							&summary,
							Some("dns"),
						)
						.await;
					}
				}
				if let Ok(t) = timings.lock() {
					emit_summary(
						&config,
						&summary,
						&t,
						if q.fallback.is_some() { 200 } else { 400 },
						true,
						Some(error.detail()),
						&global_stats,
					);
				}
				headers.append("Cache-Control", "no-store".parse().unwrap());
				if q.fallback.is_some() {
					headers.append("Content-Type", "image/png".parse().unwrap());
					return Err(
						(axum::http::StatusCode::OK, headers, (*dummy_img).clone()).into_response()
					);
				}
				return Err((axum::http::StatusCode::BAD_REQUEST, headers).into_response());
			}
		}
		current_url = next_url;
		redirects += 1;
	};
	drop(partial_image_response);
	fn add_remote_header(
		key: &'static str,
		headers: &mut HeaderMap,
		remote_headers: &reqwest::header::HeaderMap,
	) {
		if key.eq_ignore_ascii_case("Content-Type") {
			if let Some(v) = remote_headers.get(key) {
				if let Ok(value) = reqwest::header::HeaderValue::from_bytes(v.as_bytes()) {
					headers.append(key, value);
				}
			}
			return;
		}
		for v in remote_headers.get_all(key) {
			if let Ok(value) = reqwest::header::HeaderValue::from_bytes(v.as_bytes()) {
				headers.append(key, value);
			}
		}
	}
	// HTTPバージョンを記録
	{
		let ver = match resp.version() {
			reqwest::Version::HTTP_2 => {
				global_stats.http2_responses.fetch_add(1, Ordering::Relaxed);
				"2"
			}
			reqwest::Version::HTTP_11 => {
				global_stats.http1_responses.fetch_add(1, Ordering::Relaxed);
				"1.1"
			}
			reqwest::Version::HTTP_10 => {
				global_stats.http1_responses.fetch_add(1, Ordering::Relaxed);
				"1.0"
			}
			_ => "?",
		};
		if let Ok(mut t) = timings.lock() {
			t.http_version = Some(ver);
		}
	}
	let remote_headers = resp.headers();
	if let Ok(mut t) = timings.lock() {
		t.upstream_status = Some(resp.status().as_u16());
	}
	if !has_range {
		negative_cache.put(negative_key, resp.status().as_u16());
	}
	add_remote_header("Content-Disposition", &mut headers, remote_headers);
	add_remote_header("Content-Type", &mut headers, remote_headers);
	let is_img = if let Some(media) = headers.get("Content-Type") {
		let s = String::from_utf8_lossy(media.as_bytes());
		s.starts_with("image/")
	} else {
		false
	};
	if !is_img {
		add_remote_header("Content-Length", &mut headers, remote_headers);
		add_remote_header("Content-Range", &mut headers, remote_headers);
		add_remote_header("Accept-Ranges", &mut headers, remote_headers);
	}
	headers.append("Cache-Control", "no-store".parse().unwrap());
	headers.append("X-Content-Type-Options", "nosniff".parse().unwrap());
	for line in config.append_headers.iter() {
		if let Some(idx) = line.find(":") {
			if idx + 1 >= line.len() {
				continue;
			}
			if let Ok(k) = axum::http::HeaderName::from_str(&line[0..idx]) {
				if let Ok(v) = line[idx + 1..].parse() {
					headers.append(k, v);
				}
			}
		}
	}
	let result = RequestContext {
		is_accept_avif,
		headers,
		parms: q,
		src_bytes: Vec::new(),
		config: config.clone(),
		codec: Err(None),
		dummy_img,
		fontdb,
		encode_semaphore,
		buffer_budget,
		dl_permit: Some(dl_permit),
		timings: timings.clone(),
		response_cache: response_cache.clone(),
		cache_key: cache_key.clone(),
		is_static_path: summary.is_static_path,
		global_stats: global_stats.clone(),
		deadline_fallback_response_pending,
		source_cache: source_cache.clone(),
		stale_source,
	}
	.encode(resp, is_img)
	.await;

	// --- singleflight 完了通知 ---
	if let Some(ref mut guard) = flight_guard {
		// encode 結果が 200 ならキャッシュから取得してflight完了
		let entry = response_cache.get(&cache_key);
		response_cache.complete_flight(guard, entry);
	}

	// --- stale-if-error: フェッチ失敗時にstaleエントリで救済 ---
	let result = if result.is_err() {
		let has_fetch_err = timings
			.lock()
			.ok()
			.map(|t| t.fetch_err.is_some())
			.unwrap_or(false);
		if has_fetch_err {
			if let Some(stale) = response_cache.get_stale(&cache_key) {
				Err(build_stale_response(&stale, &config, &timings))
			} else {
				result
			}
		} else {
			result
		}
	} else {
		result
	};

	let (status, error_detail) = match &result {
		Ok((sc, h, _)) => (
			sc.as_u16(),
			h.get("X-Proxy-Error").and_then(|v| v.to_str().ok()),
		),
		Err(r) => (
			r.status().as_u16(),
			r.headers()
				.get("X-Proxy-Error")
				.and_then(|v| v.to_str().ok()),
		),
	};
	if upstream_429_rescue.pending {
		let served_stale = timings
			.lock()
			.ok()
			.is_some_and(|timings| matches!(timings.cache_result, Some(CacheResult::Stale)));
		if served_stale {
			upstream_429_rescue.complete("stale");
		} else if upstream_429_retry_succeeded && status < 400 {
			upstream_429_rescue.complete("retry_success");
		}
	}
	if let Ok(t) = timings.lock() {
		emit_summary(
			&config,
			&summary,
			&t,
			status,
			error_detail.is_some(),
			error_detail,
			&global_stats,
		);
	}
	result
}
#[derive(Clone)]
struct SourceTransformContext {
	is_accept_avif: bool,
	headers: HeaderMap,
	parms: RequestParams,
	config: Arc<ConfigFile>,
	dummy_img: Arc<Vec<u8>>,
	fontdb: Arc<resvg::usvg::fontdb::Database>,
	encode_semaphore: Arc<Semaphore>,
	buffer_budget: Arc<Semaphore>,
	timings: Arc<Mutex<PhaseTimings>>,
	response_cache: Arc<ResponseCache>,
	cache_key: CacheKey,
	is_static_path: bool,
	global_stats: Arc<GlobalStats>,
}
impl SourceTransformContext {
	async fn encode(
		&self,
		entry: source_cache::SourceEntry,
	) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response>
	{
		let mut headers = self.headers.clone();
		headers.insert("Cache-Control", "no-store".parse().unwrap());
		headers.insert("X-Content-Type-Options", "nosniff".parse().unwrap());
		for line in &self.config.append_headers {
			if let Some(idx) = line.find(':') {
				if idx + 1 < line.len() {
					if let Ok(key) = axum::http::HeaderName::from_str(&line[..idx]) {
						if let Ok(value) = line[idx + 1..].parse() {
							headers.append(key, value);
						}
					}
				}
			}
		}
		RequestContext {
			is_accept_avif: self.is_accept_avif,
			headers,
			parms: self.parms.clone(),
			src_bytes: Vec::new(),
			config: self.config.clone(),
			codec: Err(None),
			dummy_img: self.dummy_img.clone(),
			fontdb: self.fontdb.clone(),
			encode_semaphore: self.encode_semaphore.clone(),
			buffer_budget: self.buffer_budget.clone(),
			dl_permit: None,
			timings: self.timings.clone(),
			response_cache: self.response_cache.clone(),
			cache_key: self.cache_key.clone(),
			is_static_path: self.is_static_path,
			global_stats: self.global_stats.clone(),
			deadline_fallback_response_pending: false,
			source_cache: None,
			stale_source: None,
		}
		.encode_source(entry)
		.await
	}
}
async fn transform_source_entry(
	context: &SourceTransformContext,
	entry: source_cache::SourceEntry,
	response_cache: &Arc<ResponseCache>,
	cache_key: &CacheKey,
	flight_guard: &mut Option<cache::FlightGuard>,
	summary: &ReqSummary,
	rescue_reason: Option<&'static str>,
) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response> {
	let result = context.encode(entry).await;
	if let Some(guard) = flight_guard {
		let entry = response_cache.get(cache_key);
		response_cache.complete_flight(guard, entry);
	}
	let (status, has_error) = match &result {
		Ok((status, headers, _)) => (status.as_u16(), headers.contains_key("X-Proxy-Error")),
		Err(response) => (
			response.status().as_u16(),
			response.headers().contains_key("X-Proxy-Error"),
		),
	};
	if let Some(reason) = rescue_reason {
		context
			.global_stats
			.record_source_cache_rescue(reason, status < 400 && !has_error);
	}
	if let Ok(timings) = context.timings.lock() {
		emit_summary(
			&context.config,
			summary,
			&timings,
			status,
			rescue_reason.is_some() || has_error,
			None,
			&context.global_stats,
		);
	}
	result
}
struct RequestContext {
	is_accept_avif: bool,
	headers: HeaderMap,
	parms: RequestParams,
	src_bytes: Vec<u8>,
	config: Arc<ConfigFile>,
	codec: Result<image::ImageFormat, Option<image::ImageError>>,
	dummy_img: Arc<Vec<u8>>,
	fontdb: Arc<resvg::usvg::fontdb::Database>,
	encode_semaphore: Arc<Semaphore>,
	buffer_budget: Arc<Semaphore>,
	dl_permit: Option<tokio::sync::OwnedSemaphorePermit>,
	timings: Arc<Mutex<PhaseTimings>>,
	response_cache: Arc<ResponseCache>,
	cache_key: CacheKey,
	is_static_path: bool,
	global_stats: Arc<GlobalStats>,
	deadline_fallback_response_pending: bool,
	source_cache: Option<Arc<source_cache::SourceCache>>,
	stale_source: Option<source_cache::SourceEntry>,
}
impl RequestContext {
	/// フェーズ計測ガードを生成する(Arcを複製して保持するため self を借用し続けない)。
	pub(crate) fn phase_guard(&self, phase: Phase) -> PhaseGuard {
		PhaseGuard {
			timings: self.timings.clone(),
			start: Instant::now(),
			phase,
		}
	}
	/// ボディ受信完了時の計測を記録する。
	pub(crate) fn mark_body_done(&self, body_duration: Duration) {
		if let Ok(mut t) = self.timings.lock() {
			t.body = body_duration;
		}
	}
	fn complete_deadline_fallback_terminal(&mut self, result: &'static str) {
		if self.deadline_fallback_response_pending {
			self.deadline_fallback_response_pending = false;
			self.global_stats.observe_deadline_fallback_terminal(result);
		}
	}
	/// encode_anim のフレーム数・入出力バイト数を記録する。
	pub(crate) fn record_anim(&self, frames: u32, in_bytes: usize, out_bytes: usize) {
		if let Ok(mut t) = self.timings.lock() {
			t.anim = true;
			t.anim_frames = frames;
			t.anim_in_bytes = in_bytes;
			t.anim_out_bytes = out_bytes;
		}
	}
	/// 成功レスポンスをキャッシュに格納する。
	pub(crate) fn cache_response(&self, status: u16, headers: &HeaderMap, body: &[u8]) {
		let ct = headers
			.get("Content-Type")
			.and_then(|v| v.to_str().ok())
			.map(|s| s.to_owned());
		let cd = headers
			.get("Content-Disposition")
			.and_then(|v| v.to_str().ok())
			.map(|s| s.to_owned());
		let cc = headers
			.get("Cache-Control")
			.and_then(|v| v.to_str().ok())
			.map(|s| s.to_owned());
		self.global_stats
			.record_processed_output(ct.as_deref(), self.src_bytes.len(), body.len());
		let entry = cache::CacheEntry::new(status, ct, cd, cc, body.to_vec());
		if self.response_cache.put(self.cache_key.clone(), entry) && self.is_static_path {
			self.global_stats.record_static_insertion(body.len());
		}
	}
	fn cache_source(&self) {
		let Some(cache) = &self.source_cache else {
			return;
		};
		if !cache.can_store(self.src_bytes.len()) {
			self.global_stats.record_source_cache_write(false);
			return;
		}
		let content_type = self
			.headers
			.get("Content-Type")
			.and_then(|value| value.to_str().ok())
			.map(str::to_owned);
		let content_disposition = self
			.headers
			.get("Content-Disposition")
			.and_then(|value| value.to_str().ok())
			.map(str::to_owned);
		let entry = source_cache::SourceEntry::new(
			200,
			content_type,
			content_disposition,
			self.src_bytes.clone(),
		);
		let accepted = cache.put(self.parms.url.clone(), entry);
		self.global_stats.record_source_cache_write(accepted);
		if !accepted {
			tracing::debug!(url = %self.parms.url, "source cacheへの書込みを見送り");
		}
	}
}
impl RequestContext {
	pub fn disposition_ext(headers: &mut HeaderMap, ext: &str) {
		let k = "Content-Disposition";
		if let Some(cd) = headers.get(k) {
			let s = std::str::from_utf8(cd.as_bytes());
			if let Ok(s) = s {
				let cd = mailparse::parse_content_disposition(s);
				let cd_utf8 = cd.params.get("filename*");
				let mut name = None;
				if let Some(cd_utf8) = cd_utf8 {
					if cd_utf8.len() > 7 && cd_utf8.as_bytes()[..7].eq_ignore_ascii_case(b"UTF-8''")
					{
						name = urlencoding::decode(&cd_utf8[7..])
							.map(|s| s.to_string())
							.ok();
					}
				}
				if name.is_none() {
					if let Some(filename) = cd.params.get("filename") {
						let m_filename = format!("_:{}", filename);
						let parsed = mailparse::parse_header(m_filename.as_bytes());
						if let Ok((parsed, _)) = &parsed {
							name = Some(parsed.get_value());
						} else if !cd.params.contains_key("name") {
							name = Some(filename.clone());
						}
					}
				}
				let name = name.unwrap_or_else(|| {
					cd.params
						.get("name")
						.cloned()
						.unwrap_or_else(|| "null".to_owned())
				});
				let mut name_arr: Vec<&str> = name.split('.').collect();
				name_arr.pop();
				let name = name_arr.join(".") + ext;
				let name = urlencoding::encode(&name);
				let content_disposition =
					format!("inline; filename=\"{}\";filename*=UTF-8''{};", name, name);
				headers.remove(k);
				if let Ok(value) = content_disposition.parse() {
					headers.append(k, value);
				}
			}
		}
	}
}
impl RequestContext {
	async fn encode(
		self,
		resp: reqwest::Response,
		is_img: bool,
	) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response>
	{
		let status = resp.status();
		let resp = PreDataStream::new(resp).await;
		self.encode_stream(status, resp, is_img).await
	}

	async fn encode_source(
		mut self,
		entry: source_cache::SourceEntry,
	) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response>
	{
		self.source_cache = None;
		self.stale_source = None;
		drop(self.dl_permit.take());
		self.headers.remove("Content-Type");
		self.headers.remove("Content-Disposition");
		self.headers.remove("Content-Length");
		self.headers.remove("Content-Range");
		self.headers.remove("Accept-Ranges");
		self.headers.remove("X-Proxy-Error");
		if let Some(content_type) = &entry.content_type {
			if let Ok(value) = content_type.parse() {
				self.headers.insert("Content-Type", value);
			}
		}
		if let Some(content_disposition) = &entry.content_disposition {
			if let Ok(value) = content_disposition.parse() {
				self.headers.insert("Content-Disposition", value);
			}
		}
		let is_img = entry
			.content_type
			.as_deref()
			.and_then(|value| value.split(';').next())
			.is_some_and(|media_type| media_type.trim().starts_with("image/"));
		let status = axum::http::StatusCode::from_u16(entry.status)
			.unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
		self.encode_stream(status, PreDataStream::from_bytes(entry.body), is_img)
			.await
	}

	async fn encode_source_rescue(
		self,
		entry: source_cache::SourceEntry,
		reason: &'static str,
	) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response>
	{
		let global_stats = self.global_stats.clone();
		let result = Box::pin(self.encode_source(entry)).await;
		let served = match &result {
			Ok((status, headers, _)) => {
				status.as_u16() < 400 && !headers.contains_key("X-Proxy-Error")
			}
			Err(response) => {
				response.status().as_u16() < 400
					&& !response.headers().contains_key("X-Proxy-Error")
			}
		};
		global_stats.record_source_cache_rescue(reason, served);
		result
	}

	async fn encode_stream(
		mut self,
		status: axum::http::StatusCode,
		resp: PreDataStream,
		mut is_img: bool,
	) -> Result<(axum::http::StatusCode, HeaderMap, axum::body::Body), axum::response::Response>
	{
		let mut is_svg = false;
		let mut content_type = None;
		if let Some(media) = self.headers.get("Content-Type") {
			let s = String::from_utf8_lossy(media.as_bytes());
			if s.split(';')
				.next()
				.is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("image/svg+xml"))
			{
				is_svg = true;
			} else {
				content_type = Some(s);
			}
		}
		if !status.is_success() {
			self.complete_deadline_fallback_terminal("response_other");
			if status == axum::http::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
				if let Some(stale) = self.response_cache.get_stale(&self.cache_key) {
					return Err(build_stale_response(&stale, &self.config, &self.timings));
				}
				if let Some(entry) = self.stale_source.take() {
					let reason = if status == axum::http::StatusCode::TOO_MANY_REQUESTS {
						"429"
					} else {
						"5xx"
					};
					return Box::pin(self.encode_source_rescue(entry, reason)).await;
				}
			}
			return Err(self.remote_error_response(status));
		}
		if let Some(Ok(head)) = resp.head.as_ref() {
			//utf8にパースできて空白文字を削除した後の先頭部分が<svgの場合はsvg
			if std::str::from_utf8(head)
				.map(|s| s.trim().starts_with("<svg"))
				.unwrap_or(false)
			{
				is_svg = true;
			} else {
				self.codec = image::guess_format(head).map_err(Some);
				if self.codec.is_err() {
					if let Some(content_type) = content_type.as_ref() {
						match content_type.as_ref() {
							"image/x-targa" | "image/x-tga" => {
								self.codec = Ok(image::ImageFormat::Tga)
							}
							_ => {}
						}
					}
					if head.starts_with(&[0xFF, 0x0A])
						|| head.starts_with(&[
							0x00, 0x00, 0x00, 0x0C, 0x4A, 0x58, 0x4C, 0x20, 0x0D, 0x0A, 0x87, 0x0A,
						]) {
						is_img = true;
						self.headers.remove("Content-Type");
						self.headers
							.append("Content-Type", "image/jxl".parse().unwrap());
					}
					if head.starts_with(&[0xFF, 0x4F, 0xFF, 0x51])
						|| head.starts_with(&[
							0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A,
						]) {
						is_img = true;
						self.headers.remove("Content-Type");
						self.headers
							.append("Content-Type", "image/jp2".parse().unwrap());
					}
					if head.starts_with(&[0x49, 0x49, 0xBC]) {
						is_img = true;
						self.headers.remove("Content-Type");
						self.headers
							.append("Content-Type", "image/jxr".parse().unwrap());
					}
					if head.starts_with(b"%PDF") {
						is_img = true;
						self.headers.remove("Content-Type");
						self.headers
							.append("Content-Type", "application/pdf".parse().unwrap());
					}
					if libvips_dep::is_vips(head) {
						is_img = true;
					}
					if crate::mng::is_mng_or_jng(head) {
						is_img = true;
						self.headers.remove("Content-Type");
						self.headers
							.append("Content-Type", "image/x-mng".parse().unwrap());
					}
					#[cfg(feature = "avif-decoder")]
					if crate::avif_seq::is_avif_sequence(head) {
						is_img = true;
						self.headers.remove("Content-Type");
						self.headers
							.append("Content-Type", "image/avif".parse().unwrap());
					}
				}
			}
		}
		if is_svg {
			// バイト予算を取得(仮予約8MB)。Content-Length不明のため固定値。
			let budget_bytes = 8 * 1024 * 1024_u32;
			let budget_sem = self.buffer_budget.clone();
			let wait_start = Instant::now();
			let _budget_permit = match tokio::time::timeout(
				RESOURCE_WAIT_TIMEOUT,
				budget_sem.acquire_many(budget_bytes),
			)
			.await
			{
				Ok(Ok(permit)) => permit,
				_ => {
					self.complete_deadline_fallback_terminal("response_2xx");
					if let Ok(mut t) = self.timings.lock() {
						let elapsed = wait_start.elapsed();
						t.wait += elapsed;
						t.buffer_wait += elapsed;
					}
					let mut h = self.headers.clone();
					h.append("X-Proxy-Error", "BufferBudgetError".parse().unwrap());
					return Err((axum::http::StatusCode::SERVICE_UNAVAILABLE, h).into_response());
				}
			};
			self.global_stats.observe_buf_used(
				self.config.inflight_buffer_budget_bytes as usize - budget_sem.available_permits(),
			);
			if let Ok(mut t) = self.timings.lock() {
				let elapsed = wait_start.elapsed();
				t.wait += elapsed;
				t.buffer_wait += elapsed;
			}
			if let Err(error) = self.load_all(resp).await {
				if let Some(stale) = self.response_cache.get_stale(&self.cache_key) {
					return Err(build_stale_response(&stale, &self.config, &self.timings));
				}
				if let Some(entry) = self.stale_source.take() {
					return Box::pin(self.encode_source_rescue(entry, "body")).await;
				}
				return Err(error);
			}
			self.cache_source();
			drop(self.dl_permit.take()); // ダウンロード完了 → DL permit 解放
										 // CPU permit を取得してエンコード
			let cpu_sem = self.encode_semaphore.clone();
			let wait_start = Instant::now();
			let _cpu_permit = match tokio::time::timeout(RESOURCE_WAIT_TIMEOUT, cpu_sem.acquire())
				.await
			{
				Ok(Ok(permit)) => permit,
				_ => {
					if let Ok(mut t) = self.timings.lock() {
						let elapsed = wait_start.elapsed();
						t.wait += elapsed;
						t.cpu_wait += elapsed;
					}
					let mut h = self.headers.clone();
					h.append("X-Proxy-Error", "CpuSemaphoreError".parse().unwrap());
					return Err((axum::http::StatusCode::SERVICE_UNAVAILABLE, h).into_response());
				}
			};
			self.global_stats
				.observe_cpu_active(num_cpus::get().max(2) - cpu_sem.available_permits());
			if let Ok(mut t) = self.timings.lock() {
				let elapsed = wait_start.elapsed();
				t.wait += elapsed;
				t.cpu_wait += elapsed;
			}
			let _decode_guard = self.phase_guard(Phase::Decode);
			let src_bytes = std::mem::take(&mut self.src_bytes);
			let fontdb = self.fontdb.clone();
			let size_hint = self.image_size_hint();
			let max_decode_pixels = (self.config.max_size / 4).max(1);
			let timeout_ms = self.config.timeout;
			if let Ok(img) = crate::svg::render_svg_blocking(
				src_bytes,
				fontdb,
				size_hint,
				max_decode_pixels,
				timeout_ms,
			)
			.await
			{
				self.headers.remove("Content-Length");
				self.headers.remove("Content-Range");
				self.headers.remove("Accept-Ranges");
				self.headers.remove("Cache-Control");
				self.headers.append(
					"Cache-Control",
					"max-age=31536000, immutable".parse().unwrap(),
				);
				return Err(self.response_img(img));
			} else {
				self.headers.remove("Content-Type");
				self.headers.remove("Content-Length");
				self.headers.remove("Content-Range");
				self.headers.remove("Accept-Ranges");
				if self.parms.fallback.is_some() {
					self.headers
						.append("Content-Type", "image/png".parse().unwrap());
					return Err((
						axum::http::StatusCode::OK,
						self.headers.clone(),
						(*self.dummy_img).clone(),
					)
						.into_response());
				}
				self.headers
					.append("X-Proxy-Error", "SvgEncodeError".parse().unwrap());
				return Err(
					(axum::http::StatusCode::BAD_GATEWAY, self.headers.clone()).into_response()
				);
			}
		} else if is_img || self.codec.is_ok() {
			self.headers.remove("Content-Length");
			self.headers.remove("Content-Range");
			self.headers.remove("Accept-Ranges");
			let dummy_img = self.dummy_img.clone();
			let is_fallback = self.parms.fallback.is_some();
			let mut header = self.headers.clone();
			// バイト予算を取得(Content-Length or 仮予約8MB)
			let budget_hint = resp.content_length.unwrap_or(8 * 1024 * 1024);
			let budget_bytes = (budget_hint.min(self.config.max_size) as u32).max(1);
			let budget_sem = self.buffer_budget.clone();
			let wait_start = Instant::now();
			let _budget_permit = match tokio::time::timeout(
				RESOURCE_WAIT_TIMEOUT,
				budget_sem.acquire_many(budget_bytes),
			)
			.await
			{
				Ok(Ok(permit)) => permit,
				_ => {
					if let Ok(mut t) = self.timings.lock() {
						let elapsed = wait_start.elapsed();
						t.wait += elapsed;
						t.buffer_wait += elapsed;
					}
					header.append("X-Proxy-Error", "BufferBudgetError".parse().unwrap());
					return Err(
						(axum::http::StatusCode::SERVICE_UNAVAILABLE, header.clone())
							.into_response(),
					);
				}
			};
			self.global_stats.observe_buf_used(
				self.config.inflight_buffer_budget_bytes as usize - budget_sem.available_permits(),
			);
			if let Ok(mut t) = self.timings.lock() {
				let elapsed = wait_start.elapsed();
				t.wait += elapsed;
				t.buffer_wait += elapsed;
			}
			if let Err(error) = self.load_all(resp).await {
				if let Some(stale) = self.response_cache.get_stale(&self.cache_key) {
					return Err(build_stale_response(&stale, &self.config, &self.timings));
				}
				if let Some(entry) = self.stale_source.take() {
					return Box::pin(self.encode_source_rescue(entry, "body")).await;
				}
				return Err(error);
			}
			self.cache_source();
			drop(self.dl_permit.take()); // ダウンロード完了 → DL permit 解放
										 // --- パススルー判定 ---
										 // webp/png/jpeg/gif かつ badge/static 無 かつ寸法が目標以下かつサイズが閾値以下なら
										 // デコード・再エンコードせず元バイト列をそのまま返す。
			if self.parms.badge.is_none() && self.parms.r#static.is_none() {
				if let Ok(codec) = &self.codec {
					let is_passthrough_format = matches!(
						codec,
						image::ImageFormat::WebP
							| image::ImageFormat::Png
							| image::ImageFormat::Jpeg
							| image::ImageFormat::Gif
					);
					if is_passthrough_format
						&& self.src_bytes.len() <= self.config.passthrough_max_bytes as usize
					{
						// ヘッダ読みで寸法を取得(全デコードしない)
						let reader = image::ImageReader::new(std::io::Cursor::new(&self.src_bytes))
							.with_guessed_format();
						let dims = reader.ok().and_then(|r| r.into_dimensions().ok());
						if let Some((w, h)) = dims {
							let (max_w, max_h) = self.image_size_hint();
							if w <= max_w && h <= max_h {
								// パススルー: 元バイト列をそのまま返す
								if let Ok(mut t) = self.timings.lock() {
									t.passthrough = true;
								}
								self.headers.remove("Cache-Control");
								self.headers.append(
									"Cache-Control",
									"max-age=31536000, immutable".parse().unwrap(),
								);
								// Content-Disposition の拡張子を元フォーマットに合わせる
								let ext = match codec {
									image::ImageFormat::WebP => ".webp",
									image::ImageFormat::Png => ".png",
									image::ImageFormat::Jpeg => ".jpeg",
									image::ImageFormat::Gif => ".gif",
									_ => ".bin",
								};
								Self::disposition_ext(&mut self.headers, ext);
								self.cache_response(200, &self.headers, &self.src_bytes);
								let body = std::mem::take(&mut self.src_bytes);
								return Err((
									axum::http::StatusCode::OK,
									self.headers.clone(),
									body,
								)
									.into_response());
							}
						}
					}
				}
			}
			// CPU permit を取得してからエンコード
			let cpu_sem = self.encode_semaphore.clone();
			let wait_start = Instant::now();
			let cpu_permit =
				match tokio::time::timeout(RESOURCE_WAIT_TIMEOUT, cpu_sem.clone().acquire_owned())
					.await
				{
					Ok(Ok(permit)) => permit,
					_ => {
						self.complete_deadline_fallback_terminal("response_2xx");
						if let Ok(mut t) = self.timings.lock() {
							let elapsed = wait_start.elapsed();
							t.wait += elapsed;
							t.cpu_wait += elapsed;
						}
						header.append("X-Proxy-Error", "CpuSemaphoreError".parse().unwrap());
						return Err(
							(axum::http::StatusCode::SERVICE_UNAVAILABLE, header.clone())
								.into_response(),
						);
					}
				};
			self.global_stats
				.observe_cpu_active(num_cpus::get().max(2) - cpu_sem.available_permits());
			if let Ok(mut t) = self.timings.lock() {
				let elapsed = wait_start.elapsed();
				t.wait += elapsed;
				t.cpu_wait += elapsed;
			}
			let timeout_ms = self.config.timeout;
			let mut handle = self;
			let task = tokio::runtime::Handle::current().spawn_blocking(move || {
				let _cpu_permit = cpu_permit;
				handle.encode_img()
			});
			let abort_handle = task.abort_handle();
			let resp = match tokio::time::timeout(
				std::time::Duration::from_millis(timeout_ms.max(1)),
				task,
			)
			.await
			{
				Ok(Ok(resp)) => resp,
				Ok(Err(_)) => {
					header.append("X-Proxy-Error", "ImageEncodeThread".parse().unwrap());
					return Err(if is_fallback {
						header.remove("Content-Type");
						header.append("Content-Type", "image/png".parse().unwrap());
						(axum::http::StatusCode::OK, header, (*dummy_img).clone()).into_response()
					} else {
						(axum::http::StatusCode::INTERNAL_SERVER_ERROR, header).into_response()
					});
				}
				Err(_) => {
					abort_handle.abort();
					header.append("X-Proxy-Error", "ImageEncodeTimeout".parse().unwrap());
					return Err(if is_fallback {
						header.remove("Content-Type");
						header.append("Content-Type", "image/png".parse().unwrap());
						(axum::http::StatusCode::OK, header, (*dummy_img).clone()).into_response()
					} else {
						(axum::http::StatusCode::GATEWAY_TIMEOUT, header).into_response()
					});
				}
			};
			if is_fallback {
				return Err(if resp.status() == axum::http::StatusCode::OK {
					resp
				} else {
					let mut fallback_headers = resp.headers().clone();
					fallback_headers.remove("Content-Type");
					fallback_headers.remove("Content-Length");
					fallback_headers.append("Content-Type", "image/png".parse().unwrap());
					(
						axum::http::StatusCode::OK,
						fallback_headers,
						(*dummy_img).clone(),
					)
						.into_response()
				});
			}
			return Err(resp);
		}
		let is_browsersafe = self.headers.get("Content-Type").is_some_and(|media| {
			let content_type = String::from_utf8_lossy(media.as_bytes());
			crate::browsersafe::FILE_TYPE_BROWSERSAFE.contains(&content_type.as_ref())
		});
		if !is_browsersafe {
			self.complete_deadline_fallback_terminal("response_2xx");
			self.headers.remove("Content-Type");
			self.headers.remove("Content-Length");
			self.headers.remove("Content-Range");
			self.headers.remove("Accept-Ranges");
			self.headers
				.append("Content-Type", "image/png".parse().unwrap());
			self.headers
				.append("X-Proxy-Error", "NonBrowsersafeType".parse().unwrap());
			return Err((
				axum::http::StatusCode::OK,
				self.headers.clone(),
				(*self.dummy_img).clone(),
			)
				.into_response());
		}
		let body = axum::body::Body::from_stream(resp);
		self.complete_deadline_fallback_terminal("response_2xx");
		// ストリーミングパス: ボディ計測は行わない(パススルー)
		self.headers.remove("Cache-Control");
		self.headers.append(
			"Cache-Control",
			"max-age=31536000, immutable".parse().unwrap(),
		);
		if status == reqwest::StatusCode::PARTIAL_CONTENT {
			Ok((
				axum::http::StatusCode::PARTIAL_CONTENT,
				self.headers.clone(),
				body,
			))
		} else {
			Ok((axum::http::StatusCode::OK, self.headers.clone(), body))
		}
	}
	/// リモートからのエラーはエラーとして返す
	/// Content-Length/Content-Range を残すと空ボディと矛盾して壊れるから消す
	fn remote_error_response(mut self, status: reqwest::StatusCode) -> axum::response::Response {
		self.headers.remove("Content-Length");
		self.headers.remove("Content-Range");
		self.headers.remove("Accept-Ranges");
		self.headers.append(
			"X-Proxy-Error",
			format!("status:{}", status.as_u16()).parse().unwrap(),
		);
		if self.parms.fallback.is_some() {
			self.headers.remove("Content-Type");
			self.headers
				.append("Content-Type", "image/png".parse().unwrap());
			(
				axum::http::StatusCode::OK,
				self.headers.clone(),
				(*self.dummy_img).clone(),
			)
				.into_response()
		} else {
			let status = match status {
				reqwest::StatusCode::BAD_REQUEST => axum::http::StatusCode::BAD_REQUEST,
				reqwest::StatusCode::FORBIDDEN => axum::http::StatusCode::FORBIDDEN,
				reqwest::StatusCode::NOT_FOUND => axum::http::StatusCode::NOT_FOUND,
				reqwest::StatusCode::REQUEST_TIMEOUT => axum::http::StatusCode::GATEWAY_TIMEOUT,
				reqwest::StatusCode::GONE => axum::http::StatusCode::GONE,
				reqwest::StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => {
					axum::http::StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
				}
				_ => axum::http::StatusCode::BAD_GATEWAY,
			};
			(status, self.headers.clone()).into_response()
		}
	}
	async fn load_all(&mut self, mut resp: PreDataStream) -> Result<(), axum::response::Response> {
		let len_hint = resp
			.content_length
			.unwrap_or(2048.min(self.config.max_size));
		if len_hint > self.config.max_size {
			self.complete_deadline_fallback_terminal("response_2xx");
			self.headers
				.append("X-Proxy-Error", "ResponseTooLarge".parse().unwrap());
			return Err((axum::http::StatusCode::BAD_GATEWAY, self.headers.clone()).into_response());
		}
		// Never trust the remote Content-Length hint for pre-allocation
		// (finding #5): cap the initial reservation and let the buffer grow
		// as bytes actually arrive (still bounded by max_size below).
		const INITIAL_CAP: u64 = 16 * 1024;
		let mut response_bytes = Vec::with_capacity(len_hint.min(INITIAL_CAP) as usize);
		let body_start = Instant::now();
		while let Some(x) = resp.next().await {
			match x {
				Ok(b) => {
					if response_bytes.len() + b.len() > self.config.max_size as usize {
						self.complete_deadline_fallback_terminal("response_2xx");
						self.headers
							.append("X-Proxy-Error", "ResponseTooLarge".parse().unwrap());
						return Err((axum::http::StatusCode::BAD_GATEWAY, self.headers.clone())
							.into_response());
					}
					response_bytes.extend_from_slice(&b);
				}
				Err(e) => {
					self.complete_deadline_fallback_terminal("body_error");
					let fetch_err = classify_reqwest_error(&e);
					if let Ok(mut t) = self.timings.lock() {
						t.fetch_err = Some(fetch_err.clone());
					}
					self.headers
						.append("X-Proxy-Error", "BodyReadFailed".parse().unwrap());
					return Err(
						(axum::http::StatusCode::BAD_GATEWAY, self.headers.clone()).into_response()
					);
				}
			}
		}
		self.src_bytes = response_bytes;
		self.complete_deadline_fallback_terminal("response_2xx");
		self.mark_body_done(body_start.elapsed());
		Ok(())
	}
}
struct PreDataStream {
	content_length: Option<u64>,
	head: Option<Result<axum::body::Bytes, reqwest::Error>>,
	last: Pin<
		Box<
			dyn futures::stream::Stream<Item = Result<axum::body::Bytes, reqwest::Error>>
				+ Send
				+ Sync,
		>,
	>,
}
impl PreDataStream {
	async fn new(value: reqwest::Response) -> Self {
		let content_length = value.content_length();
		let mut stream = value.bytes_stream();
		let head = stream.next().await;
		Self {
			content_length,
			head,
			last: Box::pin(stream),
		}
	}
	fn from_bytes(value: Vec<u8>) -> Self {
		let content_length = value.len() as u64;
		Self {
			content_length: Some(content_length),
			head: Some(Ok(value.into())),
			last: Box::pin(futures::stream::empty()),
		}
	}
}
impl futures::stream::Stream for PreDataStream {
	type Item = Result<axum::body::Bytes, reqwest::Error>;

	fn poll_next(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<Option<Self::Item>> {
		let mut r = self.as_mut();
		if let Some(d) = r.head.take() {
			return std::task::Poll::Ready(Some(d));
		}
		r.last.as_mut().poll_next(cx)
	}
}

#[cfg(test)]
mod pre_data_stream_tests {
	use super::*;

	#[tokio::test]
	async fn from_bytes_yields_cached_body_once() {
		let mut stream = PreDataStream::from_bytes(b"cached source".to_vec());

		assert_eq!(stream.content_length, Some(13));
		assert_eq!(stream.next().await.unwrap().unwrap(), "cached source");
		assert!(stream.next().await.is_none());
	}
}

#[cfg(test)]
mod metrics_tests {
	use super::*;
	use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
	use opentelemetry_sdk::metrics::InMemoryMetricExporter;

	#[test]
	fn structured_log_domains_prefer_origin_and_avoid_ip_values() {
		let mut headers = HeaderMap::new();
		headers.insert(
			axum::http::header::REFERER,
			"https://referer.example/path?secret=1".parse().unwrap(),
		);
		assert_eq!(caller_domain(&headers), "referer.example");

		headers.insert(
			axum::http::header::ORIGIN,
			"https://Origin.Example:8443".parse().unwrap(),
		);
		assert_eq!(caller_domain(&headers), "origin.example");
		assert_eq!(
			domain_from_url("https://192.0.2.1/image.png", "invalid"),
			"ip"
		);
		assert_eq!(
			domain_from_url("https://[2001:db8::1]/image.png", "invalid"),
			"ip"
		);
		assert_eq!(domain_from_url("not a url", "invalid"), "invalid");
		assert_eq!(caller_domain(&HeaderMap::new()), "unknown");
	}

	#[test]
	fn request_metrics_classify_upstream_status_and_keep_interval_maxima() {
		let stats = GlobalStats::new();
		for (status, wait_ms) in [
			(200, 3),
			(302, 4),
			(403, 6),
			(404, 8),
			(410, 5),
			(429, 13),
			(503, 2),
		] {
			let timings = PhaseTimings {
				upstream_status: Some(status),
				dl_wait: Duration::from_millis(wait_ms),
				cpu_wait: Duration::from_millis(wait_ms / 2),
				..Default::default()
			};
			stats.observe_request(&timings, false);
		}
		assert_eq!(stats.upstream_2xx.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_3xx.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_other_4xx.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_404.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_410.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_429.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_5xx.load(Ordering::Relaxed), 1);
		assert_eq!(stats.dl_wait_ms.load(Ordering::Relaxed), 41);
		assert_eq!(stats.dl_wait_max_ms.load(Ordering::Relaxed), 13);
		assert_eq!(stats.cpu_wait_ms.load(Ordering::Relaxed), 19);
		assert_eq!(stats.cpu_wait_max_ms.load(Ordering::Relaxed), 6);
		stats.observe_dl_active(7);
		stats.observe_dl_active(3);
		stats.observe_cpu_active(2);
		stats.observe_buf_used(9 * 1024 * 1024);
		assert_eq!(stats.dl_active_max.load(Ordering::Relaxed), 7);
		assert_eq!(stats.cpu_active_max.load(Ordering::Relaxed), 2);
		assert_eq!(
			stats.buf_used_max_bytes.load(Ordering::Relaxed),
			9 * 1024 * 1024
		);
		stats.inc_proxy_error(&PhaseTimings::default(), Some("status:404"));
		stats.inc_proxy_error(&PhaseTimings::default(), Some("DecodeError_invalid"));
		stats.inc_proxy_error(&PhaseTimings::default(), Some("EncodeError_failed"));
		stats.inc_proxy_error(&PhaseTimings::default(), Some("length:20>10"));
		stats.inc_proxy_error(&PhaseTimings::default(), Some("Blocked address"));
		assert_eq!(stats.perr_upstream_status.load(Ordering::Relaxed), 1);
		assert_eq!(stats.decode_error.load(Ordering::Relaxed), 1);
		assert_eq!(stats.encode_error.load(Ordering::Relaxed), 1);
		assert_eq!(stats.size_reject.load(Ordering::Relaxed), 1);
		assert_eq!(stats.policy_reject.load(Ordering::Relaxed), 1);
		let fetch_error = PhaseTimings {
			fetch_err: Some("timeout".to_owned()),
			..Default::default()
		};
		stats.inc_proxy_error(&fetch_error, Some("Send:timeout"));
		assert_eq!(stats.internal_error.load(Ordering::Relaxed), 0);
		stats.record_processed_output(Some("image/webp"), 1000, 400);
		stats.record_processed_output(Some("image/jpeg; charset=binary"), 800, 500);
		assert_eq!(stats.output_webp.load(Ordering::Relaxed), 1);
		assert_eq!(stats.output_jpeg.load(Ordering::Relaxed), 1);
		assert_eq!(stats.processed_input_bytes.load(Ordering::Relaxed), 1800);
		assert_eq!(stats.processed_output_bytes.load(Ordering::Relaxed), 900);
		for result in [
			CacheResult::Hit,
			CacheResult::Miss,
			CacheResult::Joined,
			CacheResult::Evicted,
		] {
			stats.observe_request(
				&PhaseTimings {
					cache_result: Some(result),
					..Default::default()
				},
				true,
			);
		}
		assert_eq!(stats.static_requests.load(Ordering::Relaxed), 4);
		assert_eq!(stats.static_hits.load(Ordering::Relaxed), 1);
		assert_eq!(stats.static_misses.load(Ordering::Relaxed), 2);
		assert_eq!(stats.static_joined.load(Ordering::Relaxed), 1);
		assert_eq!(stats.cache_evicted_reaccesses.load(Ordering::Relaxed), 1);
		stats.record_static_insertion(1234);
		assert_eq!(stats.static_cache_insertions.load(Ordering::Relaxed), 1);
		assert_eq!(stats.static_output_bytes.load(Ordering::Relaxed), 1234);
	}

	#[test]
	fn otlp_metrics_are_cumulative_across_periodic_stats_reset() {
		let exporter = InMemoryMetricExporter::default();
		let provider = SdkMeterProvider::builder()
			.with_periodic_exporter(exporter.clone())
			.build();
		let stats = Arc::new(GlobalStats::with_otlp(Some(&provider)));
		let timings = PhaseTimings {
			dns_hit: Some(DnsHitStatus::Hit),
			upstream_status: Some(503),
			cache_result: Some(CacheResult::Stale),
			passthrough: true,
			check: Duration::from_millis(1),
			dl_wait: Duration::from_millis(2),
			ttfb: Duration::from_millis(3),
			body: Duration::from_millis(4),
			cpu_wait: Duration::from_millis(5),
			buffer_wait: Duration::from_millis(5),
			decode: Duration::from_millis(6),
			encode: Duration::from_millis(7),
			anim: true,
			anim_frames: 3,
			anim_in_bytes: 1000,
			anim_out_bytes: 400,
			fetch_err: Some("timeout".to_owned()),
			retried: true,
			fetch_retry_succeeded: true,
			..Default::default()
		};

		stats.requests.fetch_add(1, Ordering::Relaxed);
		stats
			.otlp
			.as_ref()
			.unwrap()
			.record_completion(200, false, Duration::from_millis(20));
		stats
			.otlp
			.as_ref()
			.unwrap()
			.record_domains("caller.example", "target.example", false);
		assert_eq!(stats.swap_reset(), (1, 0, 0, 0));
		stats.requests.fetch_add(1, Ordering::Relaxed);
		stats.errors.fetch_add(1, Ordering::Relaxed);
		stats.otlp.as_ref().unwrap().record_phases(&timings, true);
		stats
			.otlp
			.as_ref()
			.unwrap()
			.record_outcome(&timings, 200, false, None);
		stats.otlp.as_ref().unwrap().record_outcome(
			&PhaseTimings::default(),
			502,
			true,
			Some("DecodeError_invalid"),
		);
		stats
			.otlp
			.as_ref()
			.unwrap()
			.record_processed_output(Some("image/webp"), 1000, 400);
		stats
			.otlp
			.as_ref()
			.unwrap()
			.fetch_retry_attempts
			.add(1, &[]);
		stats.otlp.as_ref().unwrap().record_resource_snapshot(
			ResourceSnapshot {
				cache_entries: 2,
				cache_bytes: 1024,
				cache_capacity_bytes: 4096,
				singleflight_active: 1,
				downloads_active: 2,
				downloads_limit: 4,
				cpu_active: 1,
				cpu_limit: 2,
				buffer_used_bytes: 2048,
				buffer_limit_bytes: 8192,
				dns_cache_entries: 8,
				dns_cache_capacity_entries: 1024,
				uptime_seconds: 1.0,
			},
			(1, 1),
			(10, 20, 1),
		);
		stats
			.otlp
			.as_ref()
			.unwrap()
			.record_completion(503, true, Duration::from_millis(30));
		stats.observe_host_throttle(
			&Ok(HostThrottlePermit {
				waited: Duration::from_millis(10),
				throttled: true,
				shadow_decision: None,
				prefer_stale: false,
				_gate: None,
				_deadline_slot: None,
			}),
			"media.example",
		);
		stats.observe_host_throttle(
			&Ok(HostThrottlePermit {
				waited: Duration::ZERO,
				throttled: false,
				shadow_decision: None,
				prefer_stale: false,
				_gate: None,
				_deadline_slot: None,
			}),
			"media.example",
		);
		let mut rescue = Upstream429RescueGuard::new(stats.clone());
		rescue.start("media.example".to_owned());
		rescue.complete("retry_success");
		stats.observe_connect_breaker("blocked");
		stats.record_source_cache_request("fresh");
		stats.record_source_cache_request("miss");
		stats.record_source_cache_write(true);
		stats.record_source_cache_write(false);
		stats.record_source_cache_rescue("dns", true);
		stats.record_source_cache_rescue("network", false);
		let deadline_fallback: Result<(), HostThrottleRejection> = Ok(());
		stats.observe_deadline_fallback(
			&deadline_fallback,
			DeadlineFallbackContext::Initial,
			"media.example",
		);
		stats.observe_deadline_fallback_terminal("response_2xx");
		assert_eq!(stats.throttle_passed.load(Ordering::Relaxed), 1);
		assert_eq!(stats.throttle_waited.load(Ordering::Relaxed), 1);
		{
			let _active = ActiveRequestGuard::new(stats.otlp.as_ref().unwrap().clone());
		}
		assert_eq!(stats.swap_reset(), (1, 1, 0, 0));

		provider.force_flush().expect("metrics should flush");
		let exports = exporter
			.get_finished_metrics()
			.expect("metrics should be exported");
		let metrics = exports
			.last()
			.expect("one metrics export")
			.scope_metrics()
			.flat_map(|scope| scope.metrics())
			.collect::<Vec<_>>();
		let names = metrics
			.iter()
			.map(|metric| metric.name())
			.collect::<HashSet<_>>();
		for name in [
			"media_proxy_requests_total",
			"media_proxy_errors_total",
			"media_proxy_caller_domain_requests_total",
			"media_proxy_target_domain_requests_total",
			"media_proxy_requests_active",
			"media_proxy_upstream_responses_total",
			"media_proxy_request_duration",
			"media_proxy_url_check_duration",
			"media_proxy_download_wait_duration",
			"media_proxy_upstream_ttfb_duration",
			"media_proxy_upstream_body_duration",
			"media_proxy_cpu_wait_duration",
			"media_proxy_decode_duration",
			"media_proxy_encode_duration",
			"media_proxy_cache_requests_total",
			"media_proxy_cache_entries",
			"media_proxy_cache_bytes",
			"media_proxy_cache_capacity_bytes",
			"media_proxy_cache_capacity_evictions_total",
			"media_proxy_cache_expired_evictions_total",
			"media_proxy_source_cache_requests_total",
			"media_proxy_source_cache_writes_total",
			"media_proxy_source_cache_rescues_total",
			"media_proxy_source_cache_disk_read_bytes_total",
			"media_proxy_source_cache_disk_write_bytes_total",
			"media_proxy_source_cache_expired_removals_total",
			"media_proxy_singleflight_active",
			"media_proxy_static_requests_total",
			"media_proxy_downloads_active",
			"media_proxy_downloads_limit",
			"media_proxy_cpu_active",
			"media_proxy_cpu_limit",
			"media_proxy_buffer_used_bytes",
			"media_proxy_buffer_limit_bytes",
			"media_proxy_buffer_wait_duration",
			"media_proxy_outputs_total",
			"media_proxy_input_bytes_total",
			"media_proxy_output_bytes_total",
			"media_proxy_passthrough_total",
			"media_proxy_processing_errors_total",
			"media_proxy_fetch_errors_total",
			"media_proxy_host_throttle_requests_total",
			"media_proxy_host_throttle_wait_duration",
			"media_proxy_fetch_retry_attempts_total",
			"media_proxy_fetch_retry_successes_total",
			"media_proxy_connect_breaker_events_total",
			"media_proxy_upstream_429_rescue_outcomes_total",
			"media_proxy_host_throttle_deadline_fallback_outcomes_total",
			"media_proxy_host_throttle_deadline_fallback_terminal_outcomes_total",
			"media_proxy_dns_cache_requests_total",
			"media_proxy_dns_cache_entries",
			"media_proxy_dns_cache_capacity_entries",
			"media_proxy_stale_served_total",
			"media_proxy_animations_total",
			"media_proxy_animation_frames_total",
			"media_proxy_animation_input_bytes_total",
			"media_proxy_animation_output_bytes_total",
			"media_proxy_uptime",
		] {
			assert!(names.contains(name), "missing metric: {name}");
		}
		let rescue_outcomes = metrics
			.iter()
			.find(|metric| metric.name() == "media_proxy_upstream_429_rescue_outcomes_total")
			.expect("429 rescue outcome counter");
		let AggregatedMetrics::U64(MetricData::Sum(rescue_outcomes)) = rescue_outcomes.data()
		else {
			panic!("429 rescue outcomes should export as a u64 sum");
		};
		assert!(rescue_outcomes.data_points().all(|data_point| {
			data_point.attributes().any(|attribute| {
				attribute.key.as_str() == "host" && attribute.value.as_str() == "media.example"
			})
		}));
		let request_duration = metrics
			.iter()
			.find(|metric| metric.name() == "media_proxy_request_duration")
			.expect("request duration histogram");
		let AggregatedMetrics::F64(MetricData::Histogram(request_duration)) =
			request_duration.data()
		else {
			panic!("request duration should export as an f64 histogram");
		};
		assert_eq!(
			request_duration
				.data_points()
				.next()
				.expect("request duration data point")
				.bounds()
				.collect::<Vec<_>>(),
			DURATION_HISTOGRAM_BOUNDARIES
		);
		let requests = metrics
			.iter()
			.find(|metric| metric.name() == "media_proxy_requests_total")
			.expect("request counter");
		let AggregatedMetrics::U64(MetricData::Sum(requests)) = requests.data() else {
			panic!("request counter should export as a u64 sum");
		};
		assert_eq!(
			requests
				.data_points()
				.map(|data_point| data_point.value())
				.sum::<u64>(),
			2
		);
		drop(stats);
		provider.shutdown().expect("provider should shut down");
	}

	#[test]
	fn upstream_429_rescue_guard_records_each_terminal_outcome() {
		let stats = Arc::new(GlobalStats::new());
		{
			let mut guard = Upstream429RescueGuard::new(stats.clone());
			guard.start("media.example".to_owned());
			guard.complete("retry_success");
		}
		{
			let mut guard = Upstream429RescueGuard::new(stats.clone());
			guard.start("media.example".to_owned());
			guard.complete("stale");
		}
		{
			let mut guard = Upstream429RescueGuard::new(stats.clone());
			guard.start("media.example".to_owned());
		}
		assert_eq!(
			stats.upstream_429_rescue_attempts.load(Ordering::Relaxed),
			3
		);
		assert_eq!(stats.upstream_429_retry_saved.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_429_stale_saved.load(Ordering::Relaxed), 1);
		assert_eq!(stats.upstream_429_unrescued.load(Ordering::Relaxed), 1);
	}

	#[test]
	fn deadline_fallback_metrics_distinguish_wait_stages() {
		let stats = GlobalStats::new();
		let acquired: Result<(), HostThrottleRejection> = Ok(());
		stats.observe_deadline_fallback(&acquired, DeadlineFallbackContext::Initial, "other");
		for context in [
			DeadlineFallbackContext::Initial,
			DeadlineFallbackContext::Upstream429Retry,
			DeadlineFallbackContext::ConnectRetry,
		] {
			let rejected: Result<(), HostThrottleRejection> = Err(HostThrottleRejection {
				waited: Duration::ZERO,
				retry_after: Duration::from_secs(1),
				shadow_decision: None,
			});
			stats.observe_deadline_fallback(&rejected, context, "other");
		}

		assert_eq!(
			stats
				.throttle_deadline_fallback_attempts
				.load(Ordering::Relaxed),
			4
		);
		assert_eq!(
			stats
				.throttle_deadline_fallback_acquired
				.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats.throttle_initial_wait_timeouts.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats
				.throttle_429_retry_wait_timeouts
				.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats
				.throttle_connect_retry_wait_timeouts
				.load(Ordering::Relaxed),
			1
		);
	}

	#[test]
	fn deadline_fallback_terminal_metrics_distinguish_upstream_results() {
		let stats = GlobalStats::new();
		for result in [
			"response_2xx",
			"response_429",
			"response_other",
			"connect_timeout",
			"body_error",
			"request_deadline_exceeded",
		] {
			stats.observe_deadline_fallback_terminal(result);
		}

		assert_eq!(
			stats
				.throttle_deadline_fallback_response_2xx
				.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats
				.throttle_deadline_fallback_response_429
				.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats
				.throttle_deadline_fallback_response_other
				.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats
				.throttle_deadline_fallback_connect_timeout
				.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats
				.throttle_deadline_fallback_body_error
				.load(Ordering::Relaxed),
			1
		);
		assert_eq!(
			stats
				.throttle_deadline_fallback_request_deadline_exceeded
				.load(Ordering::Relaxed),
			1
		);
	}

	#[test]
	fn domain_metrics_do_not_multiply_caller_and_target_cardinality() {
		let exporter = InMemoryMetricExporter::default();
		let provider = SdkMeterProvider::builder()
			.with_periodic_exporter(exporter.clone())
			.build();
		let metrics = OtlpMetrics::new(&provider);

		for index in 0..2500 {
			metrics.record_domains(
				&format!("caller-{}.example", index % 50),
				&format!("target-{}.example", index / 50),
				false,
			);
		}

		provider.force_flush().expect("metrics should flush");
		let exports = exporter
			.get_finished_metrics()
			.expect("metrics should be exported");
		let metrics = exports
			.last()
			.expect("one metrics export")
			.scope_metrics()
			.flat_map(|scope| scope.metrics())
			.collect::<Vec<_>>();
		for name in [
			"media_proxy_caller_domain_requests_total",
			"media_proxy_target_domain_requests_total",
		] {
			let metric = metrics
				.iter()
				.find(|metric| metric.name() == name)
				.expect("domain counter");
			let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
				panic!("domain counter should export as a u64 sum");
			};
			assert_eq!(sum.data_points().count(), 50);
			assert!(sum.data_points().all(|data_point| data_point
				.attributes()
				.all(|attribute| attribute.key.as_str() != "otel.metric.overflow")));
		}

		provider.shutdown().expect("provider should shut down");
	}

	#[test]
	fn status_classes_are_low_cardinality() {
		assert_eq!(status_class(200), "2xx");
		assert_eq!(status_class(404), "4xx");
		assert_eq!(status_class(503), "5xx");
		assert_eq!(status_class(999), "other");
		assert_eq!(output_format(Some("image/jpeg")), "jpeg");
		assert_eq!(output_format(Some("image/png; charset=binary")), "png");
		assert_eq!(output_format(Some("image/webp")), "webp");
		assert_eq!(output_format(Some("image/avif")), "avif");
		assert_eq!(output_format(Some("image/gif")), "other");
		assert_eq!(proxy_error_category(Some("DecodeError")), Some("decode"));
		assert_eq!(proxy_error_category(Some("EncodeError")), Some("encode"));
		assert_eq!(proxy_error_category(Some("length:2>1")), Some("size"));
		assert_eq!(
			proxy_error_category(Some("Blocked address")),
			Some("policy")
		);
		assert_eq!(
			proxy_error_category(Some("RelativeUrlWithoutBase")),
			Some("policy")
		);
		assert_eq!(proxy_error_category(Some("unexpected")), Some("internal"));
		assert_eq!(proxy_error_category(Some("status:404")), None);
		assert_eq!(fetch_error_category("dns:lookup failed"), "dns");
		assert_eq!(fetch_error_category("connect"), "connect");
		assert_eq!(fetch_error_category("timeout"), "timeout");
		assert_eq!(fetch_error_category("reset"), "reset");
		assert_eq!(fetch_error_category("body"), "body");
		assert_eq!(fetch_error_category("throttle:wait_timeout"), "throttle");
		assert_eq!(fetch_error_category("unexpected:detail"), "other");
	}
}

#[cfg(test)]
mod network_policy_tests {
	use super::*;

	fn proactive_host_config() -> ProactiveHostConfig {
		ProactiveHostConfig {
			initial_requests_per_second: 2.0,
			initial_estimated_limit: None,
			min_requests_per_second: 0.5,
			max_requests_per_second: 2.5,
			burst: 1,
			decrease_factor: 0.5,
			increase_step: 0.1,
			increase_interval_secs: 60,
			quiet_period_secs: 120,
			target_reject_ratio: 0.01,
			burst_recovery_quiet_period_secs: 21_600,
			rate_recovery_quiet_period_secs: 86_400,
			recovery_min_samples: 1_000,
			burst_increase_step: 1,
			burst_decrease_observation_secs: 1_800,
			estimated_limit_increase_step: 0.05,
			rate_probe_observation_secs: 3_600,
			rate_probe_min_samples: 1_000,
			wait_429: Wait429Config::default(),
			mode: ProactiveThrottleMode::Shadow,
		}
	}

	fn throttle_config(host: &str) -> HostThrottleConfig {
		HostThrottleConfig {
			requests_per_second: 8.0,
			burst: 16,
			max_wait_ms: 15_000,
			max_hosts: 4096,
			queue_capacity: 1,
			observation_hosts: vec![],
			observation_interval_ms: 10_000,
			proactive_hosts: HashMap::from([(host.to_owned(), proactive_host_config())]),
			proactive_state_path: None,
			recovery_drain_rate_per_second: 0.0,
			recovery_drain_burst: default_host_throttle_recovery_drain_burst(),
			fail_open_on_wait_timeout: false,
		}
	}

	#[test]
	fn proactive_shadow_persistence_round_trip() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let directory = std::env::temp_dir().join(format!(
				"media-proxy-learning-{}-{}",
				std::process::id(),
				SystemTime::now()
					.duration_since(SystemTime::UNIX_EPOCH)
					.unwrap()
					.as_nanos()
			));
			let path = directory.join("learning.json");
			let mut config = throttle_config("media.example");
			config.queue_capacity = 64;
			config.proactive_state_path = Some(path.clone());
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle.acquire(&target, Duration::ZERO).await.unwrap();
			{
				let mut states = throttle.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				let now = Instant::now();
				shadow.rate_per_second = 0.5;
				shadow.estimated_limit = 0.75;
				shadow.learned_burst = 12;
				shadow.sample_count = 50_000;
				shadow.rate_probe = Some(RateProbeObservation {
					started: Some(now - Duration::from_secs(300)),
					initial_sample_count: 49_500,
				});
				shadow.qualified_sample_count = 9_000;
				shadow.qualified_windows_since_increase = 2;
				shadow.rate_limit_episodes = 6;
				shadow.recovery_sample_count = 500;
				shadow.recovery_rejected = 100;
				shadow.recovery_constrained_2xx = 90;
				shadow.burst_samples = VecDeque::from(vec![5; 20]);
				shadow.stable_since = now - Duration::from_secs(600);
				shadow.last_burst_blocking_429 = now - Duration::from_secs(3_600);
				shadow.last_rate_blocking_429 = now - Duration::from_secs(300);
				shadow.cooldown_until = now + Duration::from_secs(30);
				shadow.burst_low_target_since = Some(now - Duration::from_secs(300));
			}
			throttle.persist_proactive_states().await.unwrap();
			let saved: ProactiveStateFile =
				serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
			let expected = &saved.hosts["media.example"];
			let restored = HostThrottle::new(&config).unwrap();
			{
				let states = restored.states.lock().await;
				let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
				assert_eq!(shadow.rate_per_second, 0.5);
				assert_eq!(shadow.estimated_limit, 0.75);
				assert_eq!(shadow.learned_burst, 12);
				assert_eq!(shadow.tokens, 0.0);
				assert_eq!(shadow.sample_count, 50_000);
				let probe = shadow.rate_probe.as_ref().unwrap();
				assert_eq!(probe.initial_sample_count, 49_500);
				assert_eq!(
					shadow.last_refill.duration_since(probe.started.unwrap()),
					expected.rate_probe.as_ref().unwrap().elapsed.unwrap()
				);
				assert!(!probe.ready(
					shadow.last_refill,
					shadow.sample_count,
					&config.proactive_hosts["media.example"]
				));
				assert_eq!(shadow.qualified_sample_count, 9_000);
				assert_eq!(shadow.qualified_windows_since_increase, 2);
				assert_eq!(shadow.rate_limit_episodes, 6);
				assert_eq!(shadow.recovery_sample_count, 500);
				assert_eq!(shadow.recovery_rejected, 100);
				assert_eq!(shadow.recovery_constrained_2xx, 90);
				assert_eq!(shadow.burst_samples, VecDeque::from(vec![5; 20]));
				assert_eq!(
					shadow
						.last_refill
						.duration_since(shadow.last_burst_blocking_429),
					expected.burst_blocking_429_elapsed
				);
				assert_eq!(
					shadow
						.last_refill
						.duration_since(shadow.last_rate_blocking_429),
					expected.rate_blocking_429_elapsed
				);
				assert_eq!(
					shadow.last_refill.duration_since(shadow.stable_since),
					expected.stable_elapsed
				);
				assert_eq!(
					shadow.cooldown_until.duration_since(shadow.last_refill),
					expected.cooldown_remaining
				);
				assert_eq!(
					shadow
						.last_refill
						.duration_since(shadow.burst_low_target_since.unwrap()),
					expected.burst_low_target_elapsed.unwrap()
				);
			}
			restored.take_observations().await;
			let replacement: ProactiveStateFile =
				serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
			assert_eq!(replacement.hosts["media.example"].learned_burst, 12);
			assert!(!directory.join("learning.json.tmp").exists());
			let mut legacy = serde_json::to_value(&replacement).unwrap();
			legacy["hosts"]["media.example"]
				.as_object_mut()
				.unwrap()
				.remove("rate_probe");
			legacy["hosts"]["media.example"]
				.as_object_mut()
				.unwrap()
				.remove("burst_low_target_elapsed");
			std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
			let legacy_restored = HostThrottle::new(&config).unwrap();
			assert!(legacy_restored.states.lock().await["media.example"]
				.proactive_shadow
				.as_ref()
				.unwrap()
				.burst_low_target_since
				.is_none());
			assert!(legacy_restored.states.lock().await["media.example"]
				.proactive_shadow
				.as_ref()
				.unwrap()
				.rate_probe
				.is_none());
			std::fs::remove_dir_all(directory).unwrap();
		});
	}

	#[test]
	fn proactive_shadow_persistence_rejects_invalid_files_and_hosts() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let directory = std::env::temp_dir().join(format!(
				"media-proxy-invalid-learning-{}-{}",
				std::process::id(),
				SystemTime::now()
					.duration_since(SystemTime::UNIX_EPOCH)
					.unwrap()
					.as_nanos()
			));
			std::fs::create_dir_all(&directory).unwrap();
			let path = directory.join("learning.json");
			let mut config = throttle_config("media.example");
			config.proactive_state_path = Some(path.clone());
			for bytes in [
				b"broken JSON".as_slice(),
				br#"{"version":2,"hosts":{}}"#.as_slice(),
			] {
				std::fs::write(&path, bytes).unwrap();
				let throttle = HostThrottle::new(&config).unwrap();
				assert!(throttle.states.lock().await.is_empty());
			}
			std::fs::remove_file(&path).unwrap();
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle.acquire(&target, Duration::ZERO).await.unwrap();
			throttle.persist_proactive_states().await.unwrap();
			let mut saved: ProactiveStateFile =
				serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
			saved
				.hosts
				.get_mut("media.example")
				.unwrap()
				.rate_per_second = 0.0;
			std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
			let restored = HostThrottle::new(&config).unwrap();
			assert!(restored.states.lock().await.is_empty());
			saved
				.hosts
				.get_mut("media.example")
				.unwrap()
				.rate_per_second = 2.0;
			saved
				.hosts
				.get_mut("media.example")
				.unwrap()
				.estimated_limit = 8.0;
			std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
			let mut tighter_config = config.clone();
			tighter_config
				.proactive_hosts
				.get_mut("media.example")
				.unwrap()
				.max_requests_per_second = 4.0;
			let restored = HostThrottle::new(&tighter_config).unwrap();
			assert!(restored.states.lock().await.is_empty());
			let saved_host = saved.hosts.remove("media.example").unwrap();
			saved.hosts.insert("removed.example".to_owned(), saved_host);
			std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
			let restored = HostThrottle::new(&config).unwrap();
			assert!(restored.states.lock().await.is_empty());
			std::fs::remove_dir_all(directory).unwrap();
		});
	}

	#[test]
	fn proactive_shadow_persistence_write_failure_preserves_state() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let directory = std::env::temp_dir().join(format!(
				"media-proxy-unwritable-learning-{}-{}",
				std::process::id(),
				SystemTime::now()
					.duration_since(SystemTime::UNIX_EPOCH)
					.unwrap()
					.as_nanos()
			));
			std::fs::create_dir_all(&directory).unwrap();
			let path = directory.join("learning.json");
			let mut config = throttle_config("media.example");
			config.proactive_state_path = Some(path.clone());
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle.acquire(&target, Duration::ZERO).await.unwrap();
			throttle.persist_proactive_states().await.unwrap();
			let previous = std::fs::read(&path).unwrap();
			std::fs::create_dir(directory.join("learning.json.tmp")).unwrap();
			assert!(throttle.persist_proactive_states().await.is_err());
			assert_eq!(std::fs::read(&path).unwrap(), previous);
			let observations = throttle.take_observations().await;
			assert_eq!(observations.len(), 1);
			let states = throttle.states.lock().await;
			assert_eq!(
				states["media.example"]
					.proactive_shadow
					.as_ref()
					.unwrap()
					.rate_per_second,
				2.0
			);
			std::fs::remove_dir_all(directory).unwrap();
		});
	}

	#[test]
	fn proactive_shadow_rate_probe_configuration_defaults_and_validation() {
		let mut legacy = serde_json::to_value(proactive_host_config()).unwrap();
		legacy
			.as_object_mut()
			.unwrap()
			.remove("rate_probe_observation_secs");
		legacy
			.as_object_mut()
			.unwrap()
			.remove("rate_probe_min_samples");
		let restored: ProactiveHostConfig = serde_json::from_value(legacy).unwrap();
		assert_eq!(restored.rate_probe_observation_secs, 3_600);
		assert_eq!(restored.rate_probe_min_samples, 1_000);
		for (seconds, samples) in [(0, 1_000), (3_600, 0)] {
			let mut config = throttle_config("media.example");
			let proactive = config.proactive_hosts.get_mut("media.example").unwrap();
			proactive.rate_probe_observation_secs = seconds;
			proactive.rate_probe_min_samples = samples;
			assert!(HostThrottle::new(&config).is_err());
		}
	}

	#[test]
	fn metric_host_keeps_only_configured_hosts() {
		let mut config = throttle_config("media.example");
		config.observation_hosts = vec!["observed.example".to_owned()];
		let throttle = HostThrottle::new(&config).unwrap();
		let label = |url: &str| throttle.metric_host(&reqwest::Url::parse(url).unwrap());
		assert_eq!(label("https://Media.Example/a.webp"), "media.example");
		assert_eq!(label("https://observed.example/a.webp"), "observed.example");
		assert_eq!(label("https://unlisted.example/a.webp"), METRIC_HOST_OTHER);
	}

	#[test]
	fn proactive_host_config_normalizes_and_validates_exact_hosts() {
		let throttle = HostThrottle::new(&throttle_config(" Media.Example ")).unwrap();
		assert!(throttle.proactive_hosts.contains_key("media.example"));
		assert!(throttle.observation_hosts.contains("media.example"));

		assert!(HostThrottle::new(&throttle_config("https://media.example")).is_err());
		let mut invalid_rate = throttle_config("media.example");
		invalid_rate
			.proactive_hosts
			.get_mut("media.example")
			.unwrap()
			.min_requests_per_second = 3.0;
		assert!(HostThrottle::new(&invalid_rate).is_err());
		let mut invalid_path = throttle_config("media.example");
		invalid_path.proactive_state_path = Some(PathBuf::new());
		assert!(HostThrottle::new(&invalid_path).is_err());
	}

	#[test]
	fn proactive_shadow_classifies_without_changing_real_traffic() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let subdomain = reqwest::Url::parse("https://sub.media.example/image.webp").unwrap();

			for _ in 0..3 {
				let permit = throttle
					.acquire(&target, Duration::from_secs(2))
					.await
					.unwrap();
				assert!(!permit.throttled);
			}
			let unaffected = throttle
				.acquire(&subdomain, Duration::from_secs(2))
				.await
				.unwrap();
			assert!(!unaffected.throttled);

			let observations = throttle.take_observations().await;
			assert_eq!(observations.len(), 1);
			let observation = &observations[0];
			assert_eq!(observation.host, "media.example");
			assert_eq!(observation.sends, 3);
			assert_eq!(observation.shadow_passed, 1);
			assert_eq!(observation.shadow_waited, 1);
			assert_eq!(observation.shadow_rejected, 1);
			assert!(observation.shadow_wait_ms >= 499);
			assert_eq!(observation.shadow_queue_peak, 1);

			let mut extreme_config = throttle_config("slow.example");
			let proactive = extreme_config
				.proactive_hosts
				.get_mut("slow.example")
				.unwrap();
			proactive.initial_requests_per_second = f64::MIN_POSITIVE;
			proactive.min_requests_per_second = f64::MIN_POSITIVE;
			proactive.max_requests_per_second = f64::MIN_POSITIVE;
			let extreme_throttle = HostThrottle::new(&extreme_config).unwrap();
			let slow = reqwest::Url::parse("https://slow.example/image.webp").unwrap();
			for _ in 0..2 {
				extreme_throttle
					.acquire(&slow, Duration::from_secs(2))
					.await
					.unwrap();
			}
			let extreme_observations = extreme_throttle.take_observations().await;
			assert_eq!(extreme_observations[0].shadow_passed, 1);
			assert_eq!(extreme_observations[0].shadow_rejected, 1);
		});
	}

	#[test]
	fn proactive_shadow_aimd_deduplicates_and_respects_rate_bounds() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config
				.proactive_hosts
				.get_mut("media.example")
				.unwrap()
				.burst = 10;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let headers = reqwest::header::HeaderMap::new();

			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
				)
				.await;
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
				)
				.await;
			{
				let mut states = throttle.states.lock().await;
				let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
				assert_eq!(shadow.rate_per_second, 1.0);
				assert_eq!(shadow.estimated_limit, 1.8);
				assert_eq!(shadow.learned_burst, 5);
				assert_eq!(shadow.rate_limit_episodes, 1);
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.stable_since = Instant::now() - Duration::from_secs(121);
				shadow.last_burst_adjustment = Instant::now() - Duration::from_secs(61);
				shadow.burst_samples = VecDeque::from(vec![10; 10]);
			}
			throttle.take_observations().await;
			assert_eq!(
				throttle.states.lock().await["media.example"]
					.proactive_shadow
					.as_ref()
					.unwrap()
					.learned_burst,
				5
			);

			{
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("media.example").unwrap();
				state.cooldown_until = Instant::now();
				state.proactive_shadow.as_mut().unwrap().cooldown_until = Instant::now();
			}
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
				)
				.await;
			{
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("media.example").unwrap();
				state.window.shadow_waited = 1;
				let shadow = state.proactive_shadow.as_mut().unwrap();
				assert_eq!(shadow.rate_per_second, 0.5);
				assert_eq!(shadow.learned_burst, 2);
				assert_eq!(shadow.rate_limit_episodes, 2);
				shadow.stable_since = Instant::now() - Duration::from_secs(120);
				shadow.last_increase = Instant::now() - Duration::from_secs(60);
				shadow.rate_per_second = 0.85;
				shadow.estimated_limit = 0.9;
				shadow.qualified_windows_since_increase = 2;
			}
			throttle
				.observe_response(&target, reqwest::StatusCode::OK, &headers, false)
				.await;
			throttle.take_observations().await;
			let states = throttle.states.lock().await;
			assert_eq!(
				states["media.example"]
					.proactive_shadow
					.as_ref()
					.unwrap()
					.rate_per_second,
				0.9
			);
			assert_eq!(
				states["media.example"]
					.proactive_shadow
					.as_ref()
					.unwrap()
					.estimated_limit,
				0.9
			);
			drop(states);
			{
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("media.example").unwrap();
				state.window.shadow_waited = 1;
				let shadow = state.proactive_shadow.as_mut().unwrap();
				shadow.last_increase = Instant::now() - Duration::from_secs(60);
				shadow.qualified_windows_since_increase = 2;
			}
			throttle
				.observe_response(&target, reqwest::StatusCode::OK, &headers, false)
				.await;
			throttle.take_observations().await;
			let states = throttle.states.lock().await;
			let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.rate_per_second, 0.9);
			assert_eq!(shadow.estimated_limit, 0.9);
		});
	}

	#[test]
	fn proactive_shadow_logs_recovery_blockers_and_limits_frequency() {
		#[derive(Clone)]
		struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
		impl std::io::Write for LogWriter {
			fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
				self.0.lock().unwrap().extend_from_slice(bytes);
				Ok(bytes.len())
			}
			fn flush(&mut self) -> std::io::Result<()> {
				Ok(())
			}
		}
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.queue_capacity = 64;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle.acquire(&target, Duration::ZERO).await.unwrap();
			let mut states = throttle.states.lock().await;
			let state = states.get_mut("media.example").unwrap();
			let proactive = &config.proactive_hosts["media.example"];
			let output = Arc::new(std::sync::Mutex::new(Vec::new()));
			let writer = LogWriter(output.clone());
			let subscriber = tracing_subscriber::fmt()
				.without_time()
				.with_ansi(false)
				.with_writer(move || writer.clone())
				.finish();
			tracing::subscriber::with_default(subscriber, || {
				let now = Instant::now();
				let window = HostThrottleWindow {
					shadow_passed: 1,
					..HostThrottleWindow::default()
				};
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&window,
					now,
					64,
					Duration::from_secs(10),
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				for reason in [
					"proactive_recovery_deferred",
					"quiet_period",
					"insufficient_recovery_samples",
					"reject_pressure_below_target",
					"no_constrained_2xx",
					"insufficient_burst_samples",
					"burst_429_quiet_period",
					"rate_429_quiet_period",
					"no_passed_2xx",
					"no_load_evidence",
					"insufficient_qualified_windows",
					"increase_interval",
					"rate_quiet_remaining_secs=",
				] {
					assert!(text.contains(reason), "missing diagnostic {reason}: {text}");
				}
				output.lock().unwrap().clear();
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&window,
					now + Duration::from_secs(30),
					64,
					Duration::from_secs(10),
				);
				assert!(output.lock().unwrap().is_empty());
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&HostThrottleWindow::default(),
					now + Duration::from_secs(60),
					64,
					Duration::from_secs(10),
				);
				assert!(output.lock().unwrap().is_empty());
				let shadow = state.proactive_shadow.as_mut().unwrap();
				assert_eq!(shadow.last_recovery_log, Some(now));
				shadow.stable_since = now - Duration::from_secs(121);
				shadow.last_burst_blocking_429 = now - Duration::from_secs(21_601);
				shadow.last_rate_blocking_429 = now;
				shadow.last_burst_adjustment = now - Duration::from_secs(61);
				shadow.last_increase = now - Duration::from_secs(61);
				shadow.estimated_limit = shadow.rate_per_second;
				shadow.qualified_windows_since_increase = 3;
				shadow.recovery_sample_count = 1_000;
				shadow.recovery_rejected = 100;
				shadow.recovery_constrained_2xx = 90;
				shadow.burst_samples = VecDeque::from(vec![5; 10]);
				let responses = HostThrottleWindow {
					shadow_passed_2xx: 1,
					..HostThrottleWindow::default()
				};
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&responses,
					now + Duration::from_secs(60),
					64,
					Duration::from_secs(10),
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				assert!(text.contains("burst_blockers=eligible"), "{text}");
				assert!(
					text.contains(
						"rate_limit_blockers=burst_recovery_pending,rate_429_quiet_period"
					),
					"{text}"
				);
				assert!(text.contains("estimated_limit_reached"), "{text}");
				assert!(!text.contains("insufficient_recovery_samples"), "{text}");
				assert_eq!(state.proactive_shadow.as_ref().unwrap().learned_burst, 2);
				output.lock().unwrap().clear();
				let shadow = state.proactive_shadow.as_mut().unwrap();
				shadow.learned_burst = 10;
				shadow.burst_samples = VecDeque::from(vec![1; 10]);
				shadow.last_rate_blocking_429 = now - Duration::from_secs(86_400);
				shadow.recovery_sample_count = 1_000;
				shadow.recovery_rejected = 100;
				shadow.recovery_constrained_2xx = 90;
				for _ in 0..3 {
					shadow.wait_429.observe(
						reqwest::StatusCode::TOO_MANY_REQUESTS,
						now,
						&proactive.wait_429,
					);
				}
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&responses,
					now + Duration::from_secs(120),
					64,
					Duration::from_secs(10),
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				assert!(text.contains("burst_target_reached"), "{text}");
				assert!(
					text.contains("rate_limit_blockers=wait_429_short_term_pause"),
					"{text}"
				);
				assert!(text.contains("wait_response_count=3"), "{text}");
				assert!(text.contains("wait_429_count=3"), "{text}");
				assert!(text.contains("wait_429_pause_remaining_secs=180"), "{text}");
				assert_eq!(
					state.proactive_shadow.as_ref().unwrap().estimated_limit,
					2.0
				);
				output.lock().unwrap().clear();
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&responses,
					now + Duration::from_secs(300),
					64,
					Duration::from_secs(10),
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				assert!(text.contains("rate_limit_blockers=eligible"), "{text}");
				assert_eq!(
					state.proactive_shadow.as_ref().unwrap().estimated_limit,
					2.05
				);
				output.lock().unwrap().clear();
				HostThrottle::log_proactive_recovery_deferred(
					"media.example",
					state.proactive_shadow.as_mut().unwrap(),
					proactive,
					&responses,
					now + Duration::from_secs(360),
					2,
					true,
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				assert!(text.contains("rate_probe_target_pending"), "{text}");
				output.lock().unwrap().clear();
				state
					.proactive_shadow
					.as_mut()
					.unwrap()
					.rate_probe
					.as_mut()
					.unwrap()
					.started = Some(now + Duration::from_secs(300));
				HostThrottle::log_proactive_recovery_deferred(
					"media.example",
					state.proactive_shadow.as_mut().unwrap(),
					proactive,
					&responses,
					now + Duration::from_secs(420),
					2,
					true,
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				assert!(text.contains("rate_probe_observation_period"), "{text}");
				assert!(text.contains("insufficient_rate_probe_samples"), "{text}");
				assert!(text.contains("rate_probe_remaining_secs=3480"), "{text}");
				assert!(text.contains("rate_probe_new_samples=0"), "{text}");
				output.lock().unwrap().clear();
				let shadow = state.proactive_shadow.as_mut().unwrap();
				shadow.learned_burst = 10;
				shadow.burst_samples = VecDeque::from(vec![1; 60]);
				shadow.burst_low_target_since = Some(now + Duration::from_secs(300));
				HostThrottle::log_proactive_recovery_deferred(
					"media.example",
					shadow,
					proactive,
					&responses,
					now + Duration::from_secs(480),
					2,
					true,
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				assert!(
					text.contains("burst_decrease_blockers=burst_decrease_observation_period"),
					"{text}"
				);
				assert!(
					text.contains("burst_decrease_remaining_secs=1620"),
					"{text}"
				);
				output.lock().unwrap().clear();
				HostThrottle::log_proactive_recovery_deferred(
					"media.example",
					shadow,
					proactive,
					&responses,
					now + Duration::from_secs(2_100),
					2,
					true,
				);
				let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
				assert!(text.contains("burst_decrease_blockers=eligible"), "{text}");
			});
		});
	}

	#[test]
	fn proactive_shadow_burst_decrease_requires_sustained_low_target() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.queue_capacity = 64;
			config
				.proactive_hosts
				.get_mut("media.example")
				.unwrap()
				.burst = 10;
			let throttle = HostThrottle::new(&config).unwrap();
			let proactive = &config.proactive_hosts["media.example"];
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle.acquire(&target, Duration::ZERO).await.unwrap();
			let mut states = throttle.states.lock().await;
			let state = states.get_mut("media.example").unwrap();
			let now = Instant::now();
			let shadow = state.proactive_shadow.as_mut().unwrap();
			shadow.stable_since = now - Duration::from_secs(121);
			shadow.last_burst_adjustment = now - Duration::from_secs(61);
			shadow.burst_bucket_count = 0;
			let window = HostThrottleWindow {
				shadow_passed: 1,
				..HostThrottleWindow::default()
			};
			for (seconds, sample, count, burst, since) in [
				(0, 1, 59, 10, None),
				(1, 1, 60, 10, Some(1)),
				(1_800, 1, 60, 10, Some(1)),
				(1_801, 8, 60, 10, None),
				(1_802, 1, 60, 10, Some(1_802)),
				(3_601, 1, 60, 10, Some(1_802)),
				(3_602, 1, 60, 9, None),
				(3_662, 1, 60, 9, Some(3_662)),
				(5_462, 1, 60, 8, None),
			] {
				state.proactive_shadow.as_mut().unwrap().burst_samples =
					VecDeque::from(vec![sample; count]);
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&window,
					now + Duration::from_secs(seconds),
					64,
					Duration::from_secs(10),
				);
				let shadow = state.proactive_shadow.as_ref().unwrap();
				assert_eq!(shadow.learned_burst, burst, "at {seconds}s");
				assert_eq!(
					shadow.burst_low_target_since,
					since.map(|seconds| now + Duration::from_secs(seconds))
				);
			}
			state
				.proactive_shadow
				.as_mut()
				.unwrap()
				.burst_low_target_since = Some(now + Duration::from_secs(5_462));
			HostThrottle::observe_proactive_shadow_response(
				"media.example",
				state,
				proactive,
				reqwest::StatusCode::TOO_MANY_REQUESTS,
				now + Duration::from_secs(5_463),
				Duration::from_secs(5),
				Some(ProactiveShadowDecision::Pass),
			);
			let shadow = state.proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.learned_burst, 4);
			assert!(shadow.burst_low_target_since.is_none());
		});
	}

	#[test]
	fn proactive_shadow_burst_decrease_configuration_defaults_and_validation() {
		let mut legacy = serde_json::to_value(proactive_host_config()).unwrap();
		legacy
			.as_object_mut()
			.unwrap()
			.remove("burst_decrease_observation_secs");
		let restored: ProactiveHostConfig = serde_json::from_value(legacy).unwrap();
		assert_eq!(restored.burst_decrease_observation_secs, 1_800);
		let mut config = throttle_config("media.example");
		config
			.proactive_hosts
			.get_mut("media.example")
			.unwrap()
			.burst_decrease_observation_secs = 0;
		assert!(HostThrottle::new(&config).is_err());
	}

	#[test]
	fn proactive_shadow_learns_rate_and_burst_from_window_pressure() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.queue_capacity = 256;
			let proactive = config.proactive_hosts.get_mut("media.example").unwrap();
			proactive.burst_recovery_quiet_period_secs = 1;
			proactive.recovery_min_samples = 1;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			{
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("media.example").unwrap();
				state.window.responses_2xx = 10;
				state.window.shadow_passed_2xx = 10;
				state.window.shadow_waited = 8;
				state.window.shadow_waited_2xx = 8;
				state.window.shadow_rejected = 2;
				state.window.shadow_rejected_2xx = 2;
				let shadow = state.proactive_shadow.as_mut().unwrap();
				shadow.stable_since = Instant::now() - Duration::from_secs(121);
				shadow.last_burst_blocking_429 = Instant::now() - Duration::from_secs(2);
				shadow.last_rate_blocking_429 = Instant::now() - Duration::from_secs(2);
				shadow.last_increase = Instant::now() - Duration::from_secs(61);
				shadow.last_burst_adjustment = Instant::now() - Duration::from_secs(61);
				shadow.qualified_windows_since_increase = 2;
				shadow.burst_samples = VecDeque::from(vec![8; 10]);
				shadow.burst_low_target_since = Some(Instant::now() - Duration::from_secs(600));
			}

			throttle.take_observations().await;
			let states = throttle.states.lock().await;
			let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.rate_per_second, 2.1);
			assert_eq!(shadow.learned_burst, 2);
			assert!(shadow.burst_low_target_since.is_none());
			assert_eq!(shadow.sample_count, 1);
			assert_eq!(shadow.qualified_sample_count, 10);
		});
	}

	#[test]
	fn proactive_shadow_does_not_increase_without_load_evidence() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let permit = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			throttle
				.observe_response_with_shadow(
					&target,
					reqwest::StatusCode::OK,
					&reqwest::header::HeaderMap::new(),
					false,
					permit.shadow_decision,
				)
				.await;
			{
				let mut states = throttle.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.stable_since = Instant::now() - Duration::from_secs(121);
				shadow.last_increase = Instant::now() - Duration::from_secs(61);
			}

			throttle.take_observations().await;
			let states = throttle.states.lock().await;
			let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.rate_per_second, 2.0);
			assert_eq!(shadow.qualified_sample_count, 0);
		});
	}

	#[test]
	fn proactive_shadow_increases_at_load_evidence_threshold() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			{
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("media.example").unwrap();
				state.window.shadow_passed = 16;
				state.window.shadow_passed_2xx = 16;
				let shadow = state.proactive_shadow.as_mut().unwrap();
				shadow.stable_since = Instant::now() - Duration::from_secs(121);
				shadow.last_increase = Instant::now() - Duration::from_secs(61);
				shadow.qualified_windows_since_increase = 2;
			}

			throttle.take_observations().await;
			let states = throttle.states.lock().await;
			let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.rate_per_second, 2.1);
			assert_eq!(shadow.qualified_sample_count, 16);
		});
	}

	#[test]
	fn proactive_shadow_wait_429_configuration_defaults_and_validation() {
		let partial: Wait429Config =
			serde_json::from_value(serde_json::json!({"max_ratio": 0.1})).unwrap();
		assert_eq!(partial.window_secs, 300);
		assert_eq!(partial.max_ratio, 0.1);
		let mut legacy = serde_json::to_value(proactive_host_config()).unwrap();
		legacy.as_object_mut().unwrap().remove("wait_429");
		let legacy: ProactiveHostConfig = serde_json::from_value(legacy).unwrap();
		assert_eq!(legacy.wait_429.pause_secs, 300);
		let invalid = [
			Wait429Config {
				window_secs: 0,
				..Wait429Config::default()
			},
			Wait429Config {
				window_secs: 3_601,
				..Wait429Config::default()
			},
			Wait429Config {
				min_samples: 0,
				..Wait429Config::default()
			},
			Wait429Config {
				max_ratio: 0.0,
				..Wait429Config::default()
			},
			Wait429Config {
				max_ratio: f64::NAN,
				..Wait429Config::default()
			},
			Wait429Config {
				max_ratio: 1.01,
				..Wait429Config::default()
			},
			Wait429Config {
				consecutive_threshold: 0,
				..Wait429Config::default()
			},
			Wait429Config {
				pause_secs: 0,
				..Wait429Config::default()
			},
			Wait429Config {
				pause_secs: 86_401,
				..Wait429Config::default()
			},
		];
		for wait in invalid {
			let mut config = throttle_config("media.example");
			config
				.proactive_hosts
				.get_mut("media.example")
				.unwrap()
				.wait_429 = wait;
			assert!(HostThrottle::new(&config).is_err());
		}
	}

	#[test]
	fn proactive_shadow_wait_429_ratio_requires_samples_and_expires() {
		let now = Instant::now();
		let config = Wait429Config::default();
		let mut low_ratio = Wait429State::default();
		for _ in 0..100 {
			low_ratio.observe(reqwest::StatusCode::OK, now, &config);
		}
		low_ratio.observe(reqwest::StatusCode::TOO_MANY_REQUESTS, now, &config);
		assert_eq!(low_ratio.counts(now, &config), (101, 1));
		assert!(low_ratio.pause_remaining(now).is_zero());
		let mut sparse = Wait429State::default();
		for status in [
			reqwest::StatusCode::TOO_MANY_REQUESTS,
			reqwest::StatusCode::OK,
			reqwest::StatusCode::TOO_MANY_REQUESTS,
		] {
			sparse.observe(status, now, &config);
		}
		assert!(sparse.pause_remaining(now).is_zero());
		let mut high_ratio = Wait429State::default();
		for _ in 0..19 {
			high_ratio.observe(reqwest::StatusCode::OK, now, &config);
		}
		high_ratio.observe(reqwest::StatusCode::TOO_MANY_REQUESTS, now, &config);
		assert_eq!(high_ratio.counts(now, &config), (20, 1));
		assert_eq!(high_ratio.pause_remaining(now), Duration::from_secs(300));
		high_ratio.observe(
			reqwest::StatusCode::TOO_MANY_REQUESTS,
			now + Duration::from_secs(1),
			&config,
		);
		assert_eq!(
			high_ratio.paused_until,
			Some(now + Duration::from_secs(301))
		);
		high_ratio.observe(
			reqwest::StatusCode::OK,
			now + Duration::from_secs(2),
			&config,
		);
		assert_eq!(
			high_ratio.paused_until,
			Some(now + Duration::from_secs(301))
		);
		assert_eq!(
			high_ratio.counts(now + Duration::from_secs(300), &config),
			(2, 1)
		);
		assert!(high_ratio
			.pause_remaining(now + Duration::from_secs(301))
			.is_zero());
		assert_eq!(
			high_ratio.counts(now + Duration::from_secs(302), &config),
			(0, 0)
		);
	}

	#[test]
	fn proactive_shadow_wait_429_consecutive_resets_on_response_and_idle() {
		let now = Instant::now();
		let config = Wait429Config {
			min_samples: 100,
			..Wait429Config::default()
		};
		let mut state = Wait429State::default();
		for (offset, status) in [
			(0, reqwest::StatusCode::TOO_MANY_REQUESTS),
			(1, reqwest::StatusCode::TOO_MANY_REQUESTS),
			(2, reqwest::StatusCode::OK),
			(3, reqwest::StatusCode::TOO_MANY_REQUESTS),
			(4, reqwest::StatusCode::TOO_MANY_REQUESTS),
		] {
			state.observe(status, now + Duration::from_secs(offset), &config);
		}
		assert_eq!(state.consecutive, 2);
		assert!(state
			.pause_remaining(now + Duration::from_secs(4))
			.is_zero());
		state.observe(
			reqwest::StatusCode::TOO_MANY_REQUESTS,
			now + Duration::from_secs(5),
			&config,
		);
		assert_eq!(
			state.pause_remaining(now + Duration::from_secs(5)),
			Duration::from_secs(300)
		);
		state.observe(
			reqwest::StatusCode::TOO_MANY_REQUESTS,
			now + Duration::from_secs(306),
			&config,
		);
		assert_eq!(state.consecutive, 1);
		assert_eq!(
			state.counts(now + Duration::from_secs(306), &config),
			(1, 1)
		);
		assert!(state
			.pause_remaining(now + Duration::from_secs(306))
			.is_zero());
	}

	#[test]
	fn proactive_shadow_wait_429_pauses_only_short_term_rate_recovery() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.queue_capacity = 64;
			let proactive = config.proactive_hosts.get_mut("media.example").unwrap();
			proactive.burst = 10;
			proactive.initial_estimated_limit = Some(2.0);
			proactive.recovery_min_samples = 1;
			let throttle = HostThrottle::new(&config).unwrap();
			let proactive = &config.proactive_hosts["media.example"];
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle.acquire(&target, Duration::ZERO).await.unwrap();
			let mut states = throttle.states.lock().await;
			let state = states.get_mut("media.example").unwrap();
			let now = Instant::now();
			let shadow = state.proactive_shadow.as_mut().unwrap();
			shadow.stable_since = now - Duration::from_secs(121);
			shadow.last_burst_blocking_429 = now - Duration::from_secs(86_401);
			shadow.last_rate_blocking_429 = now - Duration::from_secs(86_401);
			shadow.last_increase = now - Duration::from_secs(61);
			shadow.burst_samples = VecDeque::from(vec![1; 10]);
			let passed_clock = shadow.last_rate_blocking_429;
			let window = HostThrottleWindow {
				shadow_passed: 1,
				shadow_passed_2xx: 1,
				shadow_rejected: 2,
				shadow_rejected_2xx: 2,
				..HostThrottleWindow::default()
			};
			HostThrottle::observe_proactive_shadow_response(
				"media.example",
				state,
				proactive,
				reqwest::StatusCode::TOO_MANY_REQUESTS,
				now,
				Duration::from_secs(5),
				Some(ProactiveShadowDecision::Wait),
			);
			HostThrottle::adapt_proactive_shadow_window(
				"media.example",
				state,
				proactive,
				&window,
				now,
				64,
				Duration::from_secs(10),
			);
			assert_eq!(
				state.proactive_shadow.as_ref().unwrap().estimated_limit,
				2.05
			);
			assert_eq!(
				state
					.proactive_shadow
					.as_ref()
					.unwrap()
					.last_rate_blocking_429,
				passed_clock
			);
			state.proactive_shadow.as_mut().unwrap().estimated_limit = 2.0;
			state.proactive_shadow.as_mut().unwrap().rate_probe = None;
			for _ in 0..2 {
				HostThrottle::observe_proactive_shadow_response(
					"media.example",
					state,
					proactive,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					now,
					Duration::from_secs(5),
					Some(ProactiveShadowDecision::Wait),
				);
			}
			HostThrottle::adapt_proactive_shadow_window(
				"media.example",
				state,
				proactive,
				&window,
				now,
				64,
				Duration::from_secs(10),
			);
			assert_eq!(
				state.proactive_shadow.as_ref().unwrap().estimated_limit,
				2.0
			);
			HostThrottle::adapt_proactive_shadow_window(
				"media.example",
				state,
				proactive,
				&window,
				now + Duration::from_secs(299),
				64,
				Duration::from_secs(10),
			);
			assert_eq!(
				state.proactive_shadow.as_ref().unwrap().estimated_limit,
				2.0
			);
			HostThrottle::adapt_proactive_shadow_window(
				"media.example",
				state,
				proactive,
				&window,
				now + Duration::from_secs(300),
				64,
				Duration::from_secs(10),
			);
			assert_eq!(
				state.proactive_shadow.as_ref().unwrap().estimated_limit,
				2.05
			);
			let pass_incident = now + Duration::from_secs(301);
			HostThrottle::observe_proactive_shadow_response(
				"media.example",
				state,
				proactive,
				reqwest::StatusCode::TOO_MANY_REQUESTS,
				pass_incident,
				Duration::from_secs(5),
				Some(ProactiveShadowDecision::Pass),
			);
			let limit = state.proactive_shadow.as_ref().unwrap().estimated_limit;
			assert_eq!(
				state
					.proactive_shadow
					.as_ref()
					.unwrap()
					.last_rate_blocking_429,
				pass_incident
			);
			HostThrottle::adapt_proactive_shadow_window(
				"media.example",
				state,
				proactive,
				&window,
				pass_incident + Duration::from_secs(86_399),
				64,
				Duration::from_secs(10),
			);
			assert_eq!(
				state.proactive_shadow.as_ref().unwrap().estimated_limit,
				limit
			);
			HostThrottle::adapt_proactive_shadow_window(
				"media.example",
				state,
				proactive,
				&window,
				pass_incident + Duration::from_secs(86_400),
				64,
				Duration::from_secs(10),
			);
			assert!(state.proactive_shadow.as_ref().unwrap().estimated_limit > limit);
			assert_eq!(state.window.shadow_waited_responses, 3);
			assert_eq!(state.window.shadow_waited_429, 3);
			assert_eq!(state.window.shadow_passed_responses, 1);
			assert_eq!(state.window.shadow_passed_429, 1);
		});
	}

	#[test]
	fn proactive_shadow_wait_429_state_survives_restore_and_migrates_legacy_clock() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let config = throttle_config("media.example");
			let proactive = &config.proactive_hosts["media.example"];
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle.acquire(&target, Duration::ZERO).await.unwrap();
			let mut states = throttle.states.lock().await;
			let shadow = states
				.get_mut("media.example")
				.unwrap()
				.proactive_shadow
				.as_mut()
				.unwrap();
			let now = Instant::now();
			shadow.last_burst_blocking_429 = now - Duration::from_secs(86_401);
			shadow.last_rate_blocking_429 = now - Duration::from_secs(10);
			for _ in 0..3 {
				shadow.wait_429.observe(
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					now,
					&proactive.wait_429,
				);
			}
			let bytes = serde_json::to_vec(&SavedProactiveState::capture(shadow, now)).unwrap();
			let saved: SavedProactiveState = serde_json::from_slice(&bytes).unwrap();
			let restarted = now + Duration::from_secs(3_600);
			saved.restore(shadow, restarted, &proactive.wait_429);
			assert_eq!(
				shadow.wait_429.counts(restarted, &proactive.wait_429),
				(3, 3)
			);
			assert_eq!(shadow.wait_429.consecutive, 3);
			assert_eq!(
				shadow.wait_429.pause_remaining(restarted),
				Duration::from_secs(300)
			);
			let saved: SavedProactiveState = serde_json::from_slice(&bytes).unwrap();
			let shorter = Wait429Config {
				pause_secs: 60,
				..Wait429Config::default()
			};
			saved.restore(shadow, restarted, &shorter);
			assert_eq!(
				shadow.wait_429.pause_remaining(restarted),
				Duration::from_secs(60)
			);
			let mut legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
			legacy.as_object_mut().unwrap().remove("wait_429");
			let saved: SavedProactiveState = serde_json::from_value(legacy).unwrap();
			shadow.wait_429 = Wait429State::default();
			saved.restore(shadow, restarted, &proactive.wait_429);
			assert_eq!(
				shadow.last_rate_blocking_429,
				shadow.last_burst_blocking_429
			);
			assert_eq!(
				restarted.duration_since(shadow.last_rate_blocking_429),
				Duration::from_secs(86_401)
			);
			assert!(shadow.wait_429.pause_remaining(restarted).is_zero());
		});
	}

	#[test]
	fn proactive_shadow_429_blocks_recovery_by_decision() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let headers = reqwest::header::HeaderMap::new();

			let passed = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			assert_eq!(passed.shadow_decision, Some(ProactiveShadowDecision::Pass));
			{
				let mut states = throttle.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.stable_since = Instant::now() - Duration::from_secs(1_000);
				shadow.last_burst_blocking_429 = Instant::now() - Duration::from_secs(1_000);
				shadow.last_rate_blocking_429 = Instant::now() - Duration::from_secs(1_000);
				shadow.recovery_sample_count = 100;
				shadow.recovery_rejected = 50;
				shadow.recovery_constrained_2xx = 50;
				shadow.burst_samples = VecDeque::from(vec![5; 10]);
			}

			throttle
				.observe_response_with_shadow(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
					Some(ProactiveShadowDecision::Reject),
				)
				.await;
			let states = throttle.states.lock().await;
			let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.rate_per_second, 2.0);
			assert_eq!(shadow.recovery_sample_count, 100);
			assert_eq!(shadow.recovery_rejected, 50);
			assert_eq!(shadow.recovery_constrained_2xx, 50);
			assert_eq!(shadow.burst_samples.len(), 10);
			assert!(shadow.stable_since.elapsed() >= Duration::from_secs(1_000));
			assert!(shadow.last_burst_blocking_429.elapsed() >= Duration::from_secs(1_000));
			assert!(shadow.last_rate_blocking_429.elapsed() >= Duration::from_secs(1_000));
			drop(states);

			throttle
				.observe_response_with_shadow(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
					Some(ProactiveShadowDecision::Wait),
				)
				.await;
			let states = throttle.states.lock().await;
			let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.rate_per_second, 2.0);
			assert_eq!(shadow.recovery_sample_count, 100);
			assert_eq!(shadow.burst_samples.len(), 10);
			assert!(shadow.last_burst_blocking_429.elapsed() >= Duration::from_secs(1_000));
			assert!(shadow.last_rate_blocking_429.elapsed() >= Duration::from_secs(1_000));
			assert_eq!(
				shadow
					.wait_429
					.counts(Instant::now(), &Wait429Config::default()),
				(1, 1)
			);
			assert!(shadow.wait_429.pause_remaining(Instant::now()).is_zero());
			drop(states);

			throttle
				.observe_response_with_shadow(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
					Some(ProactiveShadowDecision::Pass),
				)
				.await;
			let states = throttle.states.lock().await;
			let shadow = states["media.example"].proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.rate_per_second, 1.0);
			assert_eq!(shadow.recovery_sample_count, 0);
			assert!(shadow.burst_samples.is_empty());
			assert!(shadow.stable_since.elapsed() < Duration::from_secs(1));
			assert!(shadow.last_burst_blocking_429.elapsed() < Duration::from_secs(1));
			assert!(shadow.last_rate_blocking_429.elapsed() < Duration::from_secs(1));
		});
	}

	#[test]
	fn proactive_shadow_recovers_estimated_limit_after_burst_is_sufficient() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			let proactive = config.proactive_hosts.get_mut("media.example").unwrap();
			proactive.initial_estimated_limit = Some(2.0);
			proactive.burst = 10;
			proactive.recovery_min_samples = 1;
			proactive.rate_recovery_quiet_period_secs = 1;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();

			{
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("media.example").unwrap();
				state.window.shadow_passed = 1;
				state.window.shadow_passed_2xx = 1;
				state.window.shadow_rejected = 2;
				state.window.shadow_rejected_2xx = 2;
				let shadow = state.proactive_shadow.as_mut().unwrap();
				shadow.stable_since = Instant::now() - Duration::from_secs(121);
				shadow.last_burst_blocking_429 = Instant::now() - Duration::from_secs(2);
				shadow.last_rate_blocking_429 = Instant::now() - Duration::from_secs(2);
				shadow.last_increase = Instant::now() - Duration::from_secs(61);
				shadow.qualified_windows_since_increase = 2;
				shadow.burst_samples = VecDeque::from(vec![1; 10]);
			}

			throttle.take_observations().await;
			let mut states = throttle.states.lock().await;
			let state = states.get_mut("media.example").unwrap();
			let shadow = state.proactive_shadow.as_ref().unwrap();
			assert_eq!(shadow.learned_burst, 10);
			assert_eq!(shadow.estimated_limit, 2.05);
			assert_eq!(shadow.rate_per_second, 2.05);
			assert_eq!(shadow.recovery_sample_count, 0);
			let proactive = &config.proactive_hosts["media.example"];
			let probe = shadow.rate_probe.as_ref().unwrap();
			let started = probe.started.unwrap();
			let baseline = probe.initial_sample_count;
			assert!(!probe.ready(
				started + Duration::from_secs(3_599),
				baseline + 1_000,
				proactive
			));
			let window = HostThrottleWindow {
				shadow_passed: 1,
				shadow_passed_2xx: 1,
				shadow_rejected: 2,
				shadow_rejected_2xx: 2,
				..HostThrottleWindow::default()
			};
			for (samples, expected) in [(999, 2.05), (1_000, 2.10)] {
				state.proactive_shadow.as_mut().unwrap().sample_count = baseline + samples;
				HostThrottle::adapt_proactive_shadow_window(
					"media.example",
					state,
					proactive,
					&window,
					started + Duration::from_secs(3_600),
					64,
					Duration::from_secs(10),
				);
				assert!(
					(state.proactive_shadow.as_ref().unwrap().estimated_limit - expected).abs()
						< 1e-10
				);
			}
			let shadow = state.proactive_shadow.as_mut().unwrap();
			assert!(shadow.rate_probe.as_ref().unwrap().started.is_none());
			let pending: SavedProactiveState = serde_json::from_value(
				serde_json::to_value(SavedProactiveState::capture(
					shadow,
					started + Duration::from_secs(3_600),
				))
				.unwrap(),
			)
			.unwrap();
			pending.restore(
				shadow,
				started + Duration::from_secs(3_601),
				&proactive.wait_429,
			);
			assert!(shadow.rate_probe.as_ref().unwrap().started.is_none());
			assert!(!shadow.rate_probe.as_ref().unwrap().ready(
				started + Duration::from_secs(10_000),
				baseline + 10_000,
				proactive
			));
			HostThrottle::adapt_proactive_shadow_window(
				"media.example",
				state,
				proactive,
				&window,
				started + Duration::from_secs(3_602),
				64,
				Duration::from_secs(10),
			);
			assert_eq!(
				state
					.proactive_shadow
					.as_ref()
					.unwrap()
					.rate_probe
					.as_ref()
					.unwrap()
					.started,
				Some(started + Duration::from_secs(3_602))
			);
			HostThrottle::observe_proactive_shadow_response(
				"media.example",
				state,
				proactive,
				reqwest::StatusCode::TOO_MANY_REQUESTS,
				started + Duration::from_secs(3_603),
				Duration::from_secs(5),
				Some(ProactiveShadowDecision::Pass),
			);
			let shadow = state.proactive_shadow.as_ref().unwrap();
			assert!(shadow.rate_probe.is_none());
			assert!(shadow.estimated_limit < 2.10);
			assert_eq!(
				shadow.last_rate_blocking_429,
				started + Duration::from_secs(3_603)
			);
		});
	}

	#[test]
	fn host_throttle_bypasses_until_429_then_waits_and_recovers() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::with_limits(1.0, 2, Duration::from_secs(2), 16, 8);
			let target = reqwest::Url::parse("https://throttled.example/image.webp").unwrap();
			let other = reqwest::Url::parse("https://example.com/image.webp").unwrap();

			for _ in 0..10 {
				let permit = throttle
					.acquire(&target, Duration::from_secs(2))
					.await
					.unwrap();
				assert!(!permit.throttled);
			}

			let mut headers = reqwest::header::HeaderMap::new();
			headers.insert(reqwest::header::RETRY_AFTER, "1".parse().unwrap());
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
				)
				.await;
			assert!(throttle.is_recovering(&target).await);
			let started = Instant::now();
			let permit = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			assert!(permit.throttled);
			assert!(started.elapsed() >= Duration::from_millis(900));
			let unaffected = throttle
				.acquire(&other, Duration::from_millis(1))
				.await
				.unwrap();
			assert!(!unaffected.throttled);
			throttle
				.observe_response(&target, reqwest::StatusCode::OK, &headers, true)
				.await;
			drop(permit);
		});
	}

	#[test]
	fn retry_after_supports_seconds_and_http_dates() {
		let mut headers = reqwest::header::HeaderMap::new();
		headers.insert(reqwest::header::RETRY_AFTER, "0".parse().unwrap());
		assert_eq!(parse_retry_after(&headers), None);

		headers.insert(reqwest::header::RETRY_AFTER, "12".parse().unwrap());
		assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(12)));

		let retry_at = SystemTime::now() + Duration::from_secs(30);
		headers.insert(
			reqwest::header::RETRY_AFTER,
			httpdate::fmt_http_date(retry_at).parse().unwrap(),
		);
		let parsed = parse_retry_after(&headers).unwrap();
		assert!(parsed >= Duration::from_secs(29));
		assert!(parsed <= Duration::from_secs(30));
	}

	#[test]
	fn rate_limit_header_snapshot_captures_diagnostic_headers() {
		let mut headers = reqwest::header::HeaderMap::new();
		headers.insert(reqwest::header::RETRY_AFTER, "12".parse().unwrap());
		headers.insert("ratelimit-limit", "120".parse().unwrap());
		headers.insert("ratelimit-remaining", "0".parse().unwrap());
		headers.insert("ratelimit-reset", "9".parse().unwrap());
		headers.insert("ratelimit-policy", "120;w=60".parse().unwrap());
		headers.insert("x-ratelimit-limit", "120".parse().unwrap());
		headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
		headers.insert("x-ratelimit-reset", "9".parse().unwrap());
		headers.insert("server", "cloudflare".parse().unwrap());
		headers.insert("cf-ray", "test-ray-NRT".parse().unwrap());

		let snapshot = RateLimitHeaderSnapshot::from_headers(&headers);
		assert_eq!(snapshot.retry_after.as_deref(), Some("12"));
		assert_eq!(snapshot.retry_after_ms, Some(12_000));
		assert_eq!(snapshot.ratelimit_limit.as_deref(), Some("120"));
		assert_eq!(snapshot.ratelimit_remaining.as_deref(), Some("0"));
		assert_eq!(snapshot.ratelimit_reset.as_deref(), Some("9"));
		assert_eq!(snapshot.ratelimit_policy.as_deref(), Some("120;w=60"));
		assert_eq!(snapshot.x_ratelimit_limit.as_deref(), Some("120"));
		assert_eq!(snapshot.x_ratelimit_remaining.as_deref(), Some("0"));
		assert_eq!(snapshot.x_ratelimit_reset.as_deref(), Some("9"));
		assert_eq!(snapshot.server.as_deref(), Some("cloudflare"));
		assert_eq!(snapshot.cf_ray.as_deref(), Some("test-ray-NRT"));
	}

	#[test]
	fn negative_cache_response_preserves_status_and_disables_client_caching() {
		let config = base_config();
		let params = RequestParams {
			url: "https://example.com/missing.png".to_owned(),
			r#static: None,
			emoji: None,
			avatar: None,
			preview: None,
			badge: None,
			fallback: None,
		};
		let response = build_negative_response(404, &params, &config, &Arc::new(vec![1, 2, 3]));
		assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
		assert_eq!(
			response.headers().get("X-Proxy-Error").unwrap(),
			"status:404"
		);
		assert_eq!(response.headers().get("Cache-Control").unwrap(), "no-store");
	}

	#[test]
	fn negative_cache_response_honors_fallback() {
		let config = base_config();
		let params = RequestParams {
			url: "https://example.com/gone.png".to_owned(),
			r#static: None,
			emoji: None,
			avatar: None,
			preview: None,
			badge: None,
			fallback: Some("1".to_owned()),
		};
		let response = build_negative_response(410, &params, &config, &Arc::new(vec![1, 2, 3]));
		assert_eq!(response.status(), axum::http::StatusCode::OK);
		assert_eq!(response.headers().get("Content-Type").unwrap(), "image/png");
		assert_eq!(
			response.headers().get("X-Proxy-Error").unwrap(),
			"status:410"
		);
	}

	#[test]
	fn host_throttle_reduces_rate_on_429_and_recovers_on_success() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::with_limits(2.0, 30, Duration::from_secs(5), 16, 64);
			let target = reqwest::Url::parse("https://adaptive.example/image.webp").unwrap();
			let headers = reqwest::header::HeaderMap::new();

			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
				)
				.await;
			assert_eq!(throttle.rate_for(&target).await, Some(1.0));
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
				)
				.await;
			assert_eq!(throttle.rate_for(&target).await, Some(1.0));
			throttle
				.observe_response(&target, reqwest::StatusCode::OK, &headers, false)
				.await;
			assert_eq!(throttle.rate_for(&target).await, Some(1.0));
			assert!(throttle.is_recovering(&target).await);
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					true,
				)
				.await;
			assert_eq!(throttle.rate_for(&target).await, Some(1.0));

			// Late successes of requests sent before the 429 must not end the cooldown early.
			for _ in 0..HOST_THROTTLE_RECOVERY_SUCCESSES {
				throttle
					.observe_response(&target, reqwest::StatusCode::OK, &headers, true)
					.await;
			}
			assert_eq!(throttle.rate_for(&target).await, Some(1.0));
			assert!(throttle.is_recovering(&target).await);

			throttle
				.states
				.lock()
				.await
				.get_mut("adaptive.example")
				.unwrap()
				.cooldown_until = Instant::now();
			for _ in 0..HOST_THROTTLE_RECOVERY_SUCCESSES {
				assert!(throttle.is_recovering(&target).await);
				throttle
					.observe_response(&target, reqwest::StatusCode::OK, &headers, true)
					.await;
			}
			assert_eq!(throttle.rate_for(&target).await, Some(2.0));
			assert!(!throttle.is_recovering(&target).await);
		});
	}

	#[test]
	fn host_throttle_observation_records_and_resets_window() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut throttle = HostThrottle::with_limits(1.0, 2, Duration::from_millis(10), 16, 8);
			throttle
				.observation_hosts
				.insert("observed.example".to_owned());
			let target = reqwest::Url::parse("https://observed.example/image.webp").unwrap();
			let mut headers = reqwest::header::HeaderMap::new();
			headers.insert(reqwest::header::RETRY_AFTER, "1".parse().unwrap());

			let permit = throttle
				.acquire(&target, Duration::from_millis(10))
				.await
				.unwrap();
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&headers,
					false,
				)
				.await;
			drop(permit);
			assert!(throttle
				.acquire(&target, Duration::from_millis(10))
				.await
				.is_err());

			let observations = throttle.take_observations().await;
			assert_eq!(observations.len(), 1);
			let observation = &observations[0];
			assert_eq!(observation.host, "observed.example");
			assert_eq!(observation.sends, 1);
			assert_eq!(observation.responses_429, 1);
			assert_eq!(observation.rejected, 1);
			assert_eq!(observation.queue_peak, 1);
			assert!(observation.recovering);

			let reset = throttle.take_observations().await;
			assert!(reset.is_empty());
		});
	}

	#[test]
	fn host_throttle_recovery_wait_uses_remaining_budget_without_double_shadow_count() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.max_wait_ms = 10;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let permit = throttle
				.acquire(&target, Duration::from_millis(200))
				.await
				.unwrap();
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&reqwest::header::HeaderMap::new(),
					false,
				)
				.await;
			drop(permit);
			{
				let mut states = throttle.states.lock().await;
				states.get_mut("media.example").unwrap().cooldown_until =
					Instant::now() + Duration::from_millis(50);
			}

			let Err(rejection) = throttle.acquire(&target, Duration::from_millis(200)).await else {
				panic!("configured wait limit should reject");
			};
			let started = Instant::now();
			let recovery = throttle
				.acquire_for_recovery(
					&target,
					Duration::from_millis(200),
					rejection.shadow_decision,
				)
				.await
				.unwrap();
			assert!(started.elapsed() >= Duration::from_millis(40));
			drop(recovery);

			let states = throttle.states.lock().await;
			assert_eq!(
				states["media.example"]
					.proactive_shadow
					.as_ref()
					.unwrap()
					.sample_count,
				2
			);
		});
	}

	#[test]
	fn host_throttle_deadline_fallback_respects_cooldown() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.max_wait_ms = 1;
			let throttle = Arc::new(HostThrottle::new(&config).unwrap());
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let permit = throttle
				.acquire(&target, Duration::from_millis(100))
				.await
				.unwrap();
			throttle
				.observe_response(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&reqwest::header::HeaderMap::new(),
					false,
				)
				.await;
			drop(permit);

			let Err(rejection) = throttle.acquire(&target, Duration::from_millis(10)).await else {
				panic!("normal throttle acquisition should time out");
			};
			let fallback = throttle
				.acquire_for_deadline_fallback(
					&target,
					Duration::from_millis(50),
					rejection.shadow_decision,
				)
				.await;
			assert!(fallback.is_err());
		});
	}

	#[test]
	fn host_throttle_deadline_fallback_uses_safe_learned_rate_when_mature() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			throttle
				.acquire(&target, Duration::from_millis(100))
				.await
				.unwrap();
			let mut states = throttle.states.lock().await;
			let state = states.get_mut("media.example").unwrap();
			state.rate_per_second = 4.0;
			let shadow = state.proactive_shadow.as_mut().unwrap();
			shadow.rate_per_second = 0.5;
			shadow.qualified_sample_count = PROACTIVE_SHADOW_FALLBACK_MIN_QUALIFIED_SAMPLES - 1;
			assert_eq!(throttle.deadline_fallback_rate(state), 4.0);
			state
				.proactive_shadow
				.as_mut()
				.unwrap()
				.qualified_sample_count = PROACTIVE_SHADOW_FALLBACK_MIN_QUALIFIED_SAMPLES;
			assert_eq!(throttle.deadline_fallback_rate(state), 4.0);
			state.proactive_shadow.as_mut().unwrap().rate_limit_episodes = 1;
			assert_eq!(throttle.deadline_fallback_rate(state), 0.5);
		});
	}

	#[test]
	fn host_throttle_deadline_fallback_has_bounded_concurrency() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = Arc::new(HostThrottle::new(&throttle_config("media.example")).unwrap());
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let fallback = throttle
				.acquire_for_deadline_fallback(&target, Duration::from_millis(50), None)
				.await
				.unwrap();
			let second = throttle.clone();
			let second_target = target.clone();
			let blocked = tokio::spawn(async move {
				second
					.acquire_for_deadline_fallback(&second_target, Duration::from_millis(5), None)
					.await
			});
			assert!(blocked.await.unwrap().is_err());
			drop(fallback);
		});
	}

	#[test]
	fn wait_timeout_fails_open_only_when_enabled() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let target = reqwest::Url::parse("https://reactive.example/image.webp").unwrap();
			let timed_out = || -> Result<HostThrottlePermit, HostThrottleRejection> {
				Err(HostThrottleRejection {
					waited: Duration::from_secs(20),
					retry_after: Duration::from_secs(1),
					shadow_decision: None,
				})
			};
			let contexts = [
				DeadlineFallbackContext::Initial,
				DeadlineFallbackContext::Upstream429Retry,
				DeadlineFallbackContext::ConnectRetry,
			];

			// Disabled: every path still answers 503 and counts the timeout.
			let throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			let stats = GlobalStats::new();
			for context in contexts {
				assert!(
					!record_deadline_fallback(
						&throttle,
						&target,
						"other",
						&stats,
						context,
						&timed_out(),
						false
					)
					.await
				);
			}
			assert_eq!(
				stats.throttle_initial_wait_timeouts.load(Ordering::Relaxed),
				1
			);
			assert_eq!(
				stats
					.throttle_429_retry_wait_timeouts
					.load(Ordering::Relaxed),
				1
			);
			assert_eq!(
				stats
					.throttle_connect_retry_wait_timeouts
					.load(Ordering::Relaxed),
				1
			);
			assert_eq!(stats.throttle_wait_fail_open.load(Ordering::Relaxed), 0);

			// Enabled: every path sends instead, and the send is counted on the host.
			let mut config = throttle_config("media.example");
			config.fail_open_on_wait_timeout = true;
			let throttle = HostThrottle::new(&config).unwrap();
			let stats = GlobalStats::new();
			for context in contexts {
				assert!(
					record_deadline_fallback(
						&throttle,
						&target,
						"other",
						&stats,
						context,
						&timed_out(),
						false
					)
					.await
				);
			}
			assert_eq!(stats.throttle_wait_fail_open.load(Ordering::Relaxed), 3);
			assert_eq!(
				stats
					.throttle_deadline_fallback_attempts
					.load(Ordering::Relaxed),
				3
			);
			assert_eq!(
				stats.throttle_initial_wait_timeouts.load(Ordering::Relaxed),
				0
			);
			// An acquired slot is not a timeout and does not fail open.
			let acquired: Result<HostThrottlePermit, HostThrottleRejection> =
				Ok(HostThrottlePermit {
					waited: Duration::ZERO,
					throttled: true,
					shadow_decision: None,
					prefer_stale: false,
					_gate: None,
					_deadline_slot: None,
				});
			assert!(
				!record_deadline_fallback(
					&throttle,
					&target,
					"other",
					&stats,
					DeadlineFallbackContext::Initial,
					&acquired,
					false
				)
				.await
			);
			// A request that was already sent once this way answers 503 instead.
			assert!(
				!record_deadline_fallback(
					&throttle,
					&target,
					"other",
					&stats,
					DeadlineFallbackContext::Upstream429Retry,
					&timed_out(),
					true
				)
				.await
			);
			assert_eq!(stats.throttle_wait_fail_open.load(Ordering::Relaxed), 3);
			assert_eq!(
				stats
					.throttle_429_retry_wait_timeouts
					.load(Ordering::Relaxed),
				1
			);

			// During a cooldown every path answers 503; once it is over, sending resumes.
			let set_cooldown = |until: Instant| {
				let throttle = &throttle;
				async move {
					throttle
						.states
						.lock()
						.await
						.get_mut("reactive.example")
						.unwrap()
						.cooldown_until = until;
				}
			};
			set_cooldown(Instant::now() + Duration::from_secs(5)).await;
			for context in contexts {
				assert!(
					!record_deadline_fallback(
						&throttle,
						&target,
						"other",
						&stats,
						context,
						&timed_out(),
						false
					)
					.await
				);
			}
			assert_eq!(stats.throttle_wait_fail_open.load(Ordering::Relaxed), 3);
			assert_eq!(
				stats.throttle_initial_wait_timeouts.load(Ordering::Relaxed),
				1
			);
			set_cooldown(Instant::now()).await;
			assert!(
				record_deadline_fallback(
					&throttle,
					&target,
					"other",
					&stats,
					DeadlineFallbackContext::Initial,
					&timed_out(),
					false
				)
				.await
			);

			throttle
				.record_fail_open_response(&target, reqwest::StatusCode::OK)
				.await;
			throttle
				.record_fail_open_response(&target, reqwest::StatusCode::TOO_MANY_REQUESTS)
				.await;
			let states = throttle.states.lock().await;
			let window = &states["reactive.example"].window;
			assert_eq!(window.fail_open_sends, 4);
			assert_eq!(window.sends, 4);
			assert_eq!(window.fail_open_2xx, 1);
			assert_eq!(window.fail_open_429, 1);
		});
	}

	#[test]
	fn host_throttle_fetches_image_after_cooldown() {
		use std::io::Read as _;

		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let address = listener.local_addr().unwrap();
		let server = std::thread::spawn(move || {
			for status in [429, 200] {
				let (mut stream, _) = listener.accept().unwrap();
				let mut request = [0_u8; 1024];
				let _ = stream.read(&mut request).unwrap();
				let response = if status == 429 {
					"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
				} else {
					"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 5\r\nConnection: close\r\n\r\nimage"
				};
				stream.write_all(response.as_bytes()).unwrap();
			}
		});

		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::with_limits(1.0, 2, Duration::from_secs(2), 16, 8);
			let target = reqwest::Url::parse(&format!("http://{address}/image.png")).unwrap();
			let client = reqwest::Client::new();

			let first_permit = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			let first = client.get(target.clone()).send().await.unwrap();
			assert_eq!(first.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
			throttle
				.observe_response(&target, first.status(), first.headers(), false)
				.await;
			drop(first_permit);

			let started = Instant::now();
			let second_permit = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			assert!(started.elapsed() >= Duration::from_millis(900));
			let second = client.get(target.clone()).send().await.unwrap();
			assert_eq!(second.status(), reqwest::StatusCode::OK);
			throttle
				.observe_response(&target, second.status(), second.headers(), true)
				.await;
			assert_eq!(second.bytes().await.unwrap().as_ref(), b"image");
			drop(second_permit);
		});
		server.join().unwrap();
	}

	#[test]
	fn host_throttle_config_defaults_for_existing_config() {
		let mut value = serde_json::to_value(base_config()).unwrap();
		value.as_object_mut().unwrap().remove("host_throttle");
		let config: ConfigFile = serde_json::from_value(value).unwrap();
		assert!(config.host_throttle.is_none());
	}

	#[test]
	fn proactive_hosts_default_for_existing_host_throttle_config() {
		let config: HostThrottleConfig = serde_json::from_value(serde_json::json!({
			"requests_per_second": 8.0,
			"burst": 16,
			"max_wait_ms": 15000,
			"max_hosts": 4096,
			"queue_capacity": 256,
			"observation_hosts": [],
			"observation_interval_ms": 10000
		}))
		.unwrap();
		assert!(config.proactive_hosts.is_empty());
		assert!(HostThrottle::new(&config).is_ok());
	}

	#[test]
	fn proactive_wait_only_waits_and_fails_open_on_reject() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.queue_capacity = 1;
			let proactive = config.proactive_hosts.get_mut("media.example").unwrap();
			proactive.mode = ProactiveThrottleMode::WaitOnly;
			proactive.initial_requests_per_second = 8.0;
			proactive.initial_estimated_limit = Some(8.0);
			proactive.max_requests_per_second = 8.0;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let first = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			assert_eq!(first.shadow_decision, Some(ProactiveShadowDecision::Pass));
			{
				let mut states = throttle.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.tokens = 0.0;
				shadow.last_refill = Instant::now();
			}
			let started = Instant::now();
			let waited = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			assert_eq!(waited.shadow_decision, Some(ProactiveShadowDecision::Wait));
			assert!(started.elapsed() >= Duration::from_millis(100));
			assert!(waited.waited >= Duration::from_millis(100));
			assert!(waited.throttled);
			throttle
				.observe_response_with_shadow(
					&target,
					reqwest::StatusCode::OK,
					&reqwest::header::HeaderMap::new(),
					waited.throttled,
					waited.shadow_decision,
				)
				.await;
			{
				let mut states = throttle.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.tokens = -100.0;
				shadow.last_refill = Instant::now();
			}
			let started = Instant::now();
			let rejected = throttle
				.acquire(&target, Duration::from_secs(2))
				.await
				.unwrap();
			assert_eq!(
				rejected.shadow_decision,
				Some(ProactiveShadowDecision::Reject)
			);
			assert!(started.elapsed() < Duration::from_millis(100));
			assert!(rejected.waited.is_zero());
			assert!(!rejected.throttled);
			throttle
				.observe_response_with_shadow(
					&target,
					reqwest::StatusCode::OK,
					&reqwest::header::HeaderMap::new(),
					rejected.throttled,
					rejected.shadow_decision,
				)
				.await;
			let states = throttle.states.lock().await;
			let state = &states["media.example"];
			assert_eq!(state.window.sends, 3);
			assert_eq!(state.window.throttled, 1);
			assert_eq!(state.window.shadow_passed, 1);
			assert_eq!(state.window.shadow_waited, 1);
			assert_eq!(state.window.shadow_rejected, 1);
			assert_eq!(state.window.shadow_rejected_2xx, 1);
			drop(states);
			{
				let mut states = throttle.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.tokens = 0.0;
				shadow.last_refill = Instant::now();
			}
			let started = Instant::now();
			let deadline_fallback = throttle
				.acquire(&target, Duration::from_millis(20))
				.await
				.unwrap();
			assert_eq!(
				deadline_fallback.shadow_decision,
				Some(ProactiveShadowDecision::Reject)
			);
			assert!(started.elapsed() < Duration::from_millis(100));
			assert!(!deadline_fallback.throttled);
		});
	}

	#[test]
	fn recovery_end_paces_queued_requests_and_fails_open() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			config.queue_capacity = 8;
			config.max_wait_ms = 2_000;
			config.recovery_drain_rate_per_second = -1.0;
			assert!(HostThrottle::new(&config).is_err());
			config.recovery_drain_rate_per_second = 10.0;
			config.recovery_drain_burst = 0;
			assert!(HostThrottle::new(&config).is_err());
			config.recovery_drain_burst = 1;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://reactive.example/image.webp").unwrap();
			let budget = Duration::from_secs(2);
			throttle.acquire(&target, budget).await.unwrap();

			// Recovery ends while requests are still queued: draining starts.
			let held_slots = {
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("reactive.example").unwrap();
				state.recovering = true;
				state.queue_slots.clone().try_acquire_many_owned(3).unwrap()
			};
			for _ in 0..HOST_THROTTLE_RECOVERY_SUCCESSES {
				throttle
					.observe_response(
						&target,
						reqwest::StatusCode::OK,
						&reqwest::header::HeaderMap::new(),
						true,
					)
					.await;
			}
			assert!(throttle.states.lock().await["reactive.example"].draining);

			// The burst token goes out at once; the next request waits for the drain pace.
			let first = throttle.acquire(&target, budget).await.unwrap();
			assert!(first.throttled);
			let started = Instant::now();
			throttle.acquire(&target, budget).await.unwrap();
			assert!(started.elapsed() >= Duration::from_millis(80));

			// A pace slower than the remaining budget sends instead of rejecting.
			{
				let mut states = throttle.states.lock().await;
				let state = states.get_mut("reactive.example").unwrap();
				state.drain_tokens = -100.0;
			}
			let started = Instant::now();
			assert!(throttle
				.acquire(&target, Duration::from_millis(200))
				.await
				.is_ok());
			assert!(started.elapsed() < Duration::from_millis(100));
			{
				let states = throttle.states.lock().await;
				let window = &states["reactive.example"].window;
				assert_eq!(window.drain_waited, 2);
				assert_eq!(window.drain_fail_open, 1);
				assert_eq!(window.rejected, 0);
			}

			// Draining ends once the queue is empty.
			drop(held_slots);
			throttle.acquire(&target, budget).await.unwrap();
			assert!(!throttle.states.lock().await["reactive.example"].draining);
		});
	}

	#[test]
	fn reactive_cooldown_prefers_stale_for_any_host() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			let target = reqwest::Url::parse("https://reactive.example/image.webp").unwrap();
			let budget = Duration::from_secs(1);
			throttle
				.observe_response_with_shadow(
					&target,
					reqwest::StatusCode::TOO_MANY_REQUESTS,
					&reqwest::header::HeaderMap::new(),
					false,
					None,
				)
				.await;

			let started = Instant::now();
			let stale = throttle
				.acquire_preferring_stale(&target, budget, true)
				.await
				.unwrap();
			assert!(stale.prefer_stale);
			assert!(started.elapsed() < Duration::from_millis(50));

			// Without stale the request still waits for the cooldown, which exceeds the budget.
			assert!(throttle
				.acquire_preferring_stale(&target, budget, false)
				.await
				.is_err());

			let states = throttle.states.lock().await;
			let window = &states["reactive.example"].window;
			assert_eq!(window.stale_instead_of_cooldown, 1);
			assert_eq!(window.sends, 0);
		});
	}

	#[test]
	fn proactive_wait_only_prefers_stale_for_wait_and_reject() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		runtime.block_on(async {
			let mut config = throttle_config("media.example");
			let proactive = config.proactive_hosts.get_mut("media.example").unwrap();
			proactive.mode = ProactiveThrottleMode::WaitOnly;
			proactive.initial_requests_per_second = 8.0;
			proactive.initial_estimated_limit = Some(8.0);
			proactive.max_requests_per_second = 8.0;
			let throttle = HostThrottle::new(&config).unwrap();
			let target = reqwest::Url::parse("https://media.example/image.webp").unwrap();
			let budget = Duration::from_secs(2);
			let passed = throttle
				.acquire_preferring_stale(&target, budget, true)
				.await
				.unwrap();
			assert_eq!(passed.shadow_decision, Some(ProactiveShadowDecision::Pass));
			assert!(!passed.prefer_stale);
			let throttle_ref = &throttle;
			let set_tokens = |tokens: f64| async move {
				let mut states = throttle_ref.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.tokens = tokens;
				shadow.last_refill = Instant::now();
			};
			set_tokens(0.0).await;
			let started = Instant::now();
			let waited = throttle
				.acquire_preferring_stale(&target, budget, true)
				.await
				.unwrap();
			assert_eq!(waited.shadow_decision, Some(ProactiveShadowDecision::Wait));
			assert!(waited.prefer_stale);
			assert!(started.elapsed() < Duration::from_millis(50));
			{
				let states = throttle.states.lock().await;
				let tokens = states["media.example"]
					.proactive_shadow
					.as_ref()
					.unwrap()
					.tokens;
				assert!(
					(tokens - 0.0).abs() < 0.1,
					"wait token must be refunded: {tokens}"
				);
			}
			set_tokens(-100.0).await;
			let rejected = throttle
				.acquire_preferring_stale(&target, budget, true)
				.await
				.unwrap();
			assert_eq!(
				rejected.shadow_decision,
				Some(ProactiveShadowDecision::Reject)
			);
			assert!(rejected.prefer_stale);
			let fallback = throttle
				.acquire_for_recovery(&target, budget, rejected.shadow_decision)
				.await
				.unwrap();
			assert!(!fallback.prefer_stale);
			{
				let states = throttle.states.lock().await;
				let window = &states["media.example"].window;
				assert_eq!(window.sends, 2);
				assert_eq!(window.stale_instead_of_wait, 1);
				assert_eq!(window.stale_instead_of_reject, 1);
			}

			let shadow_throttle = HostThrottle::new(&throttle_config("media.example")).unwrap();
			shadow_throttle.acquire(&target, budget).await.unwrap();
			{
				let mut states = shadow_throttle.states.lock().await;
				let shadow = states
					.get_mut("media.example")
					.unwrap()
					.proactive_shadow
					.as_mut()
					.unwrap();
				shadow.tokens = -100.0;
				shadow.last_refill = Instant::now();
			}
			let shadow_reject = shadow_throttle
				.acquire_preferring_stale(&target, budget, true)
				.await
				.unwrap();
			assert_eq!(
				shadow_reject.shadow_decision,
				Some(ProactiveShadowDecision::Reject)
			);
			assert!(!shadow_reject.prefer_stale);
		});
	}

	#[test]
	fn operational_config_enables_proactive_shadow_host() {
		let config: ConfigFile =
			serde_json::from_str(include_str!("../config.media-proxy.jiskey.dev.json")).unwrap();
		let throttle = HostThrottle::new(config.host_throttle.as_ref().unwrap()).unwrap();
		assert!(throttle.fail_open_on_wait_timeout);
		let proactive = throttle
			.proactive_hosts
			.get("media.misskeyusercontent.com")
			.unwrap();
		assert_eq!(proactive.initial_requests_per_second, 0.5642550371870102);
		assert_eq!(proactive.initial_estimated_limit, Some(0.5642550371870102));
		assert_eq!(proactive.min_requests_per_second, 0.5);
		assert_eq!(proactive.max_requests_per_second, 8.0);
		assert_eq!(proactive.burst, 1);
		assert_eq!(proactive.target_reject_ratio, 0.01);
		assert_eq!(proactive.mode, ProactiveThrottleMode::WaitOnly);
	}

	fn test_dns_cache(timeout: Duration) -> DnsCache {
		DnsCache::new(Duration::from_secs(60), Duration::from_secs(1), timeout, 16)
	}
	fn base_config() -> ConfigFile {
		ConfigFile {
			bind_addr: "0.0.0.0:12766".to_owned(),
			timeout: 10000,
			user_agent: "test".to_owned(),
			max_size: 1024,
			proxy: None,
			filter_type: FilterType::Triangle,
			max_pixels: 2048,
			append_headers: vec![],
			load_system_fonts: false,
			webp_quality: 75.0,
			encode_avif: false,
			allowed_networks: None,
			blocked_networks: None,
			blocked_hosts: None,
			unix_socket_permissions: None,
			slow_log_ms: default_slow_log_ms(),
			enable_cache: false,
			cache_max_bytes: default_cache_max_bytes(),
			cache_entry_max_bytes: default_cache_entry_max_bytes(),
			cache_ttl_secs: default_cache_ttl_secs(),
			negative_cache_404_ttl_secs: default_negative_cache_404_ttl_secs(),
			negative_cache_410_ttl_secs: default_negative_cache_410_ttl_secs(),
			negative_cache_max_entries: default_negative_cache_max_entries(),
			passthrough_max_bytes: default_passthrough_max_bytes(),
			dns_negative_ttl_secs: default_dns_negative_ttl_secs(),
			dns_timeout_ms: default_dns_timeout_ms(),
			dns_ttl_secs: default_dns_ttl_secs(),
			dns_cache_max_entries: default_dns_cache_max_entries(),
			jpeg_quality: default_jpeg_quality(),
			webp_method: default_webp_method(),
			max_concurrent_downloads: default_max_concurrent_downloads(),
			inflight_buffer_budget_bytes: default_inflight_buffer_budget(),
			connect_timeout_ms: default_connect_timeout_ms(),
			fetch_retry_delay_ms: default_fetch_retry_delay_ms(),
			host_throttle: None,
			connect_breaker: None,
			cache_stale_max_secs: default_cache_stale_max_secs(),
			enable_source_cache: false,
			source_cache_path: default_source_cache_path(),
			source_cache_capacity_bytes: default_source_cache_capacity_bytes(),
			source_cache_entry_max_bytes: default_source_cache_entry_max_bytes(),
			source_cache_ttl_secs: default_source_cache_ttl_secs(),
			source_cache_stale_secs: default_source_cache_stale_secs(),
			otlp_metrics_endpoint: None,
			otlp_export_interval_ms: default_otlp_export_interval_ms(),
			otlp_service_name: default_otlp_service_name(),
		}
	}
	#[test]
	fn dns_cache_max_entries_defaults_for_existing_config() {
		let mut value = serde_json::to_value(base_config()).unwrap();
		value
			.as_object_mut()
			.unwrap()
			.remove("dns_cache_max_entries");
		let config: ConfigFile = serde_json::from_value(value).unwrap();
		assert_eq!(config.dns_cache_max_entries, 1024);
	}
	#[test]
	fn otlp_metrics_defaults_for_existing_config() {
		let mut value = serde_json::to_value(base_config()).unwrap();
		let object = value.as_object_mut().unwrap();
		object.remove("otlp_metrics_endpoint");
		object.remove("otlp_export_interval_ms");
		object.remove("otlp_service_name");
		let config: ConfigFile = serde_json::from_value(value).unwrap();
		assert_eq!(config.otlp_metrics_endpoint, None);
		assert_eq!(config.otlp_export_interval_ms, 5000);
		assert_eq!(config.otlp_service_name, "media-proxy-rs");
	}
	#[test]
	fn source_cache_defaults_for_existing_config() {
		let mut value = serde_json::to_value(base_config()).unwrap();
		let object = value.as_object_mut().unwrap();
		object.remove("enable_source_cache");
		object.remove("source_cache_path");
		object.remove("source_cache_capacity_bytes");
		object.remove("source_cache_entry_max_bytes");
		object.remove("source_cache_ttl_secs");
		object.remove("source_cache_stale_secs");

		let config: ConfigFile = serde_json::from_value(value).unwrap();
		assert!(!config.enable_source_cache);
		assert_eq!(config.source_cache_path, "/var/cache/media-proxy/source");
		assert_eq!(config.source_cache_capacity_bytes, 25 * 1024 * 1024 * 1024);
		assert_eq!(config.source_cache_entry_max_bytes, 32 * 1024 * 1024);
		assert_eq!(config.source_cache_ttl_secs, 12 * 60 * 60);
		assert_eq!(config.source_cache_stale_secs, 24 * 60 * 60);
	}
	#[test]
	fn unavailable_otlp_collector_does_not_block_initialization() {
		let mut config = base_config();
		config.otlp_metrics_endpoint = Some("http://127.0.0.1:9/v1/metrics".to_owned());
		let start = Instant::now();
		let provider = init_otlp_metrics(&config)
			.expect("valid endpoint should initialize")
			.expect("configured endpoint should enable exporter");
		assert!(start.elapsed() < Duration::from_secs(1));
		provider
			.shutdown_with_timeout(Duration::from_secs(1))
			.expect("empty provider should shut down");
	}
	#[test]
	fn invalid_otlp_settings_are_rejected() {
		let mut config = base_config();
		config.otlp_metrics_endpoint = Some("http://127.0.0.1:4318/v1/metrics".to_owned());
		config.otlp_export_interval_ms = 0;
		assert!(init_otlp_metrics(&config).is_err());
		config.otlp_export_interval_ms = 5000;
		config.otlp_service_name.clear();
		assert!(init_otlp_metrics(&config).is_err());
	}
	#[test]
	fn dns_retry_counters_reset_as_an_interval() {
		let cache = test_dns_cache(Duration::from_millis(20));
		cache.retry_attempts.fetch_add(2, Ordering::Relaxed);
		cache.retry_saved.fetch_add(1, Ordering::Relaxed);
		assert_eq!(cache.swap_reset_retries(), (2, 1));
		assert_eq!(cache.swap_reset_retries(), (0, 0));
	}
	#[test]
	fn parse_valid_config() {
		let mut c = base_config();
		c.allowed_networks = Some(vec!["127.0.0.1/32".to_owned()]);
		c.blocked_networks = Some(vec!["10.0.0.0/8".to_owned()]);
		c.blocked_hosts = Some(vec!["Example.COM".to_owned()]);
		let policy = NetworkPolicy::from_config(&c).expect("valid config should parse");
		assert!(policy.blocked_hosts.contains("example.com"));
	}
	#[test]
	fn parse_invalid_network_fails() {
		let mut c = base_config();
		c.blocked_networks = Some(vec!["not-a-cidr".to_owned()]);
		assert!(NetworkPolicy::from_config(&c).is_err());
	}
	#[test]
	fn check_url_error_headers_do_not_expose_details() {
		let errors = [
			CheckUrlError::InvalidUrl("attacker\r\nvalue".to_owned()),
			CheckUrlError::UnsupportedScheme("internal-scheme".to_owned()),
			CheckUrlError::PolicyDenied("10.0.0.1".to_owned()),
			CheckUrlError::ResolveFailed("private-dns-error".to_owned()),
		];
		assert_eq!(
			errors.map(|error| error.as_header()),
			[
				"InvalidUrl",
				"UnsupportedScheme",
				"PolicyDenied",
				"ResolveFailed"
			]
		);
	}
	#[test]
	fn disposition_filename_star_preserves_original_case() {
		let mut headers = HeaderMap::new();
		headers.insert(
			"Content-Disposition",
			"attachment; filename*=UTF-8''Mixed%20Case.PNG"
				.parse()
				.unwrap(),
		);
		RequestContext::disposition_ext(&mut headers, ".webp");
		let disposition = headers
			.get("Content-Disposition")
			.unwrap()
			.to_str()
			.unwrap();
		assert!(disposition.contains("Mixed%20Case.webp"));
	}
	#[test]
	fn private_ipv4_blocked_without_allow() {
		let c = base_config();
		let policy = NetworkPolicy::from_config(&c).unwrap();
		assert!(policy
			.check_ipv4(&std::net::Ipv4Addr::new(10, 0, 0, 1))
			.is_err());
		assert!(policy
			.check_ipv4(&std::net::Ipv4Addr::new(8, 8, 8, 8))
			.is_ok());
	}
	#[test]
	fn allowed_overrides_private() {
		let mut c = base_config();
		c.allowed_networks = Some(vec!["10.1.2.3/32".to_owned()]);
		let policy = NetworkPolicy::from_config(&c).unwrap();
		assert!(policy
			.check_ipv4(&std::net::Ipv4Addr::new(10, 1, 2, 3))
			.is_ok());
		assert!(policy
			.check_ipv4(&std::net::Ipv4Addr::new(10, 1, 2, 4))
			.is_err());
	}
	#[test]
	fn dns_flight_guard_removes_cancelled_owner() {
		let cache = test_dns_cache(Duration::from_millis(20));
		let tx = cache.force_register("cancelled.test");
		{
			let _guard = DnsFlightGuard {
				cache: &cache,
				host: "cancelled.test".to_owned(),
				tx,
				active: true,
			};
		}
		assert!(cache.try_subscribe("cancelled.test").is_none());
	}
	#[test]
	fn dns_flight_guard_does_not_remove_replacement() {
		let cache = test_dns_cache(Duration::from_millis(20));
		let old_tx = cache.force_register("replaced.test");
		let guard = DnsFlightGuard {
			cache: &cache,
			host: "replaced.test".to_owned(),
			tx: old_tx,
			active: true,
		};
		let new_tx = cache.force_register("replaced.test");
		drop(guard);
		let rx = cache
			.try_subscribe("replaced.test")
			.expect("replacement flight should remain");
		assert!(rx.same_channel(&new_tx.subscribe()));
	}
	#[test]
	fn dns_resolve_recovers_from_stale_flight() {
		let cache = test_dns_cache(Duration::from_millis(20));
		let _stale_tx = cache.force_register("localhost");
		let runtime = tokio::runtime::Runtime::new().unwrap();
		let start = Instant::now();
		let result = runtime.block_on(cache.resolve("localhost", 80));
		assert!(result.is_ok());
		assert!(start.elapsed() < Duration::from_secs(1));
	}
}

#[cfg(test)]
mod cache_tests {
	use super::cache::*;
	use super::{select_stale_rescue, source_cache, StaleRescue};
	use std::sync::Arc;
	use std::time::Duration;

	fn test_cache() -> Arc<ResponseCache> {
		Arc::new(ResponseCache::new(CacheConfig {
			enabled: true,
			max_bytes: 1024 * 1024,
			entry_max_bytes: 512 * 1024,
			ttl: Duration::from_secs(60),
			stale_max: Duration::from_secs(86400),
		}))
	}
	fn test_key() -> CacheKey {
		CacheKey {
			url: "https://example.com/test.png".to_owned(),
			is_static: false,
			emoji: false,
			avatar: false,
			preview: false,
			badge: false,
			accept_avif: false,
		}
	}
	#[test]
	fn fingerprint_is_stable_and_does_not_expose_input() {
		let fingerprint = fingerprint_bytes(b"abc");
		assert_eq!(fingerprint, "ba7816bf8f01cfea414140de5dae2223");
		assert_eq!(fingerprint.len(), 32);
		assert!(!fingerprint.contains("abc"));
	}
	#[test]
	fn cache_hit_after_put() {
		let cache = test_cache();
		let key = test_key();
		let entry = CacheEntry::new(200, Some("image/png".to_owned()), None, None, vec![1, 2, 3]);
		cache.put(key.clone(), entry);
		let hit = cache.get(&key);
		assert!(hit.is_some());
		assert_eq!(hit.unwrap().body, vec![1, 2, 3]);
	}
	#[test]
	fn transformed_stale_takes_priority_without_consuming_source_stale() {
		let cache = ResponseCache::new(CacheConfig {
			enabled: true,
			max_bytes: 1024 * 1024,
			entry_max_bytes: 512 * 1024,
			ttl: Duration::ZERO,
			stale_max: Duration::from_secs(60),
		});
		let key = test_key();
		cache.put(
			key.clone(),
			CacheEntry::new(200, Some("image/webp".to_owned()), None, None, vec![1]),
		);
		let mut source_stale = Some(source_cache::SourceEntry::new(
			200,
			Some("image/png".to_owned()),
			None,
			vec![2],
		));

		let rescue = select_stale_rescue(&cache, &key, &mut source_stale);

		assert!(matches!(rescue, Some(StaleRescue::Transformed(entry)) if entry.body == vec![1]));
		assert!(source_stale.is_some());
	}
	#[test]
	fn cache_miss_when_disabled() {
		let cache = Arc::new(ResponseCache::new(CacheConfig {
			enabled: false,
			max_bytes: 1024 * 1024,
			entry_max_bytes: 512 * 1024,
			ttl: Duration::from_secs(60),
			stale_max: Duration::from_secs(86400),
		}));
		let key = test_key();
		let entry = CacheEntry::new(200, Some("image/png".to_owned()), None, None, vec![1, 2, 3]);
		cache.put(key.clone(), entry);
		assert!(cache.get(&key).is_none());
	}
	#[test]
	fn cache_skip_non_200() {
		let cache = test_cache();
		let key = test_key();
		let entry = CacheEntry::new(502, None, None, None, vec![1, 2, 3]);
		cache.put(key.clone(), entry);
		assert!(cache.get(&key).is_none());
	}
	#[test]
	fn cache_evicts_on_capacity() {
		let cache = Arc::new(ResponseCache::new(CacheConfig {
			enabled: true,
			max_bytes: 1024,
			entry_max_bytes: 600,
			ttl: Duration::from_secs(60),
			stale_max: Duration::from_secs(86400),
		}));
		let key1 = CacheKey {
			url: "a".to_owned(),
			is_static: false,
			emoji: false,
			avatar: false,
			preview: false,
			badge: false,
			accept_avif: false,
		};
		let key2 = CacheKey {
			url: "b".to_owned(),
			is_static: false,
			emoji: false,
			avatar: false,
			preview: false,
			badge: false,
			accept_avif: false,
		};
		// 各エントリは body + 256 のオーバーヘッド。body=300 → size=556。2つで1112 > 1024
		cache.put(
			key1.clone(),
			CacheEntry::new(200, None, None, None, vec![0; 300]),
		);
		cache.put(
			key2.clone(),
			CacheEntry::new(200, None, None, None, vec![0; 300]),
		);
		// key1 は追い出されているはず
		assert!(cache.get(&key1).is_none());
		assert!(cache.was_capacity_evicted(&key1));
		assert!(!cache.was_capacity_evicted(&key2));
		assert!(cache.get(&key2).is_some());
		assert_eq!(cache.cumulative_evictions(), (1, 0));
		assert_eq!(cache.swap_reset_evictions(), (1, 0));
		assert_eq!(cache.swap_reset_evictions(), (0, 0));
		assert_eq!(cache.cumulative_evictions(), (1, 0));
		cache.put(
			key1.clone(),
			CacheEntry::new(200, None, None, None, vec![0; 300]),
		);
		assert!(!cache.was_capacity_evicted(&key1));
	}
	#[test]
	fn singleflight_count_tracks_active_guards() {
		let cache = test_cache();
		assert_eq!(cache.inflight_count(), 0);
		let guard = cache
			.start_flight(test_key())
			.expect("first request should own the flight");
		assert_eq!(cache.inflight_count(), 1);
		drop(guard);
		assert_eq!(cache.inflight_count(), 0);
	}
	#[test]
	fn cache_skip_oversized_entry() {
		let cache = Arc::new(ResponseCache::new(CacheConfig {
			enabled: true,
			max_bytes: 1024 * 1024,
			entry_max_bytes: 100,
			ttl: Duration::from_secs(60),
			stale_max: Duration::from_secs(86400),
		}));
		let key = test_key();
		// body=200 + overhead=256 → size=456 > entry_max_bytes=100
		cache.put(
			key.clone(),
			CacheEntry::new(200, None, None, None, vec![0; 200]),
		);
		assert!(cache.get(&key).is_none());
	}
}

/// 外部由来バイトを含むエラーの`X-Proxy-Error`値を生成
///
/// ヘッダ不正文字を含む場合があり、unwrapしてはならない(finding #3)
fn error_header_value(
	msg: impl AsRef<str>,
	fallback: &'static str,
) -> reqwest::header::HeaderValue {
	reqwest::header::HeaderValue::from_bytes(msg.as_ref().as_bytes())
		.unwrap_or_else(|_| reqwest::header::HeaderValue::from_static(fallback))
}
