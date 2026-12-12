//! Per-host breaker for upstream hosts that stop accepting connections.
//!
//! After `failure_threshold` consecutive connection-phase failures (connect error or
//! timeout before a response), requests to the host fail immediately for `open_secs`
//! instead of waiting for the connect timeout again. When that period ends, a single
//! request probes the host: success closes the breaker, failure reopens it with the
//! period doubled up to `max_open_secs`. Any HTTP response counts as success, because
//! the host was reachable.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectBreakerConfig {
	#[serde(default = "default_failure_threshold")]
	pub failure_threshold: u32,
	#[serde(default = "default_open_secs")]
	pub open_secs: u64,
	#[serde(default = "default_max_open_secs")]
	pub max_open_secs: u64,
	#[serde(default = "default_max_hosts")]
	pub max_hosts: usize,
}

fn default_failure_threshold() -> u32 {
	3
}

fn default_open_secs() -> u64 {
	60
}

fn default_max_open_secs() -> u64 {
	600
}

fn default_max_hosts() -> usize {
	4096
}

/// How long a probe may take before another request is allowed to probe.
const PROBE_GRACE: Duration = Duration::from_secs(30);
/// Closed hosts without failures for this long are dropped when the table is full.
const IDLE_TTL: Duration = Duration::from_secs(3600);

#[derive(Debug, PartialEq, Eq)]
pub enum BreakerDecision {
	/// Send normally.
	Allow,
	/// The open period ended: this request checks whether the host is back.
	Probe,
	/// Fail without connecting; the host is expected to be back after this long.
	Open(Duration),
}

/// The breaker for a host closed because a request got an HTTP response.
#[derive(Debug, PartialEq, Eq)]
pub struct Closed {
	/// How long the host was blocked, from the first opening until now.
	pub blocked_for: Duration,
	/// How many times the breaker opened before the host came back.
	pub open_count: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FailureOutcome {
	/// Counted, still below the threshold.
	Counted,
	/// The breaker opened (or reopened after a failed probe) for this long.
	Opened(Duration),
	/// The breaker was already open; nothing changed.
	AlreadyOpen,
}

struct HostState {
	consecutive_failures: u32,
	/// Number of times the breaker opened in a row without a success in between.
	open_count: u32,
	open_until: Option<Instant>,
	/// When the breaker first opened in the current run of openings.
	opened_at: Option<Instant>,
	/// When the current probe started; failures outside a probe do not reopen.
	probe_started: Option<Instant>,
	last_seen: Instant,
}

pub struct ConnectBreaker {
	failure_threshold: u32,
	open: Duration,
	max_open: Duration,
	max_hosts: usize,
	hosts: Mutex<HashMap<String, HostState>>,
}

impl ConnectBreaker {
	pub fn new(config: &ConnectBreakerConfig) -> Result<Self, String> {
		if config.failure_threshold == 0 {
			return Err("connect_breaker.failure_threshold must be greater than 0".to_owned());
		}
		if config.open_secs == 0 || config.max_open_secs < config.open_secs {
			return Err(
				"connect_breaker requires open_secs > 0 and max_open_secs >= open_secs".to_owned(),
			);
		}
		if config.max_hosts == 0 {
			return Err("connect_breaker.max_hosts must be greater than 0".to_owned());
		}
		Ok(Self {
			failure_threshold: config.failure_threshold,
			open: Duration::from_secs(config.open_secs),
			max_open: Duration::from_secs(config.max_open_secs),
			max_hosts: config.max_hosts,
			hosts: Mutex::new(HashMap::new()),
		})
	}

	pub fn check(&self, host: &str) -> BreakerDecision {
		self.check_at(host, Instant::now())
	}

	/// Records that the host answered. Returns how the breaker closed if it was open.
	pub fn record_success(&self, host: &str) -> Option<Closed> {
		self.record_success_at(host, Instant::now())
	}

	fn record_success_at(&self, host: &str, now: Instant) -> Option<Closed> {
		let mut hosts = self.hosts.lock().unwrap();
		let state = hosts.remove(host)?;
		let opened_at = state.opened_at?;
		Some(Closed {
			blocked_for: now.saturating_duration_since(opened_at),
			open_count: state.open_count,
		})
	}

	pub fn record_failure(&self, host: &str) -> FailureOutcome {
		self.record_failure_at(host, Instant::now())
	}

	fn check_at(&self, host: &str, now: Instant) -> BreakerDecision {
		let mut hosts = self.hosts.lock().unwrap();
		let Some(state) = hosts.get_mut(host) else {
			return BreakerDecision::Allow;
		};
		state.last_seen = now;
		match (state.open_until, state.probe_started) {
			(None, _) => BreakerDecision::Allow,
			(Some(until), _) if now < until => BreakerDecision::Open(until - now),
			// Hold other requests back while one request probes.
			(Some(_), Some(started)) if now.duration_since(started) < PROBE_GRACE => {
				BreakerDecision::Open(PROBE_GRACE - now.duration_since(started))
			}
			(Some(_), _) => {
				state.probe_started = Some(now);
				BreakerDecision::Probe
			}
		}
	}

	fn record_failure_at(&self, host: &str, now: Instant) -> FailureOutcome {
		let mut hosts = self.hosts.lock().unwrap();
		if !hosts.contains_key(host) && hosts.len() >= self.max_hosts {
			hosts.retain(|_, state| {
				state.open_until.is_some() || now.duration_since(state.last_seen) < IDLE_TTL
			});
			if hosts.len() >= self.max_hosts {
				return FailureOutcome::Counted;
			}
		}
		let state = hosts.entry(host.to_owned()).or_insert(HostState {
			consecutive_failures: 0,
			open_count: 0,
			open_until: None,
			opened_at: None,
			probe_started: None,
			last_seen: now,
		});
		state.last_seen = now;
		state.consecutive_failures = state.consecutive_failures.saturating_add(1);
		if state.open_until.is_some() {
			// Outside a probe, this request started connecting before the breaker opened.
			if state.probe_started.take().is_none() {
				return FailureOutcome::AlreadyOpen;
			}
		} else if state.consecutive_failures < self.failure_threshold {
			return FailureOutcome::Counted;
		}
		let shift = state.open_count.min(16);
		let period = self
			.open
			.checked_mul(1 << shift)
			.unwrap_or(self.max_open)
			.min(self.max_open);
		state.open_count = state.open_count.saturating_add(1);
		state.open_until = Some(now + period);
		state.opened_at.get_or_insert(now);
		FailureOutcome::Opened(period)
	}

	pub fn open_hosts(&self) -> usize {
		let now = Instant::now();
		self.hosts
			.lock()
			.unwrap()
			.values()
			.filter(|state| state.open_until.is_some_and(|until| now < until))
			.count()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn breaker() -> ConnectBreaker {
		ConnectBreaker::new(&ConnectBreakerConfig {
			failure_threshold: 3,
			open_secs: 60,
			max_open_secs: 240,
			max_hosts: 16,
		})
		.unwrap()
	}

	#[test]
	fn opens_after_consecutive_failures_and_probes_after_the_period() {
		let breaker = breaker();
		let start = Instant::now();
		assert_eq!(
			breaker.record_failure_at("dead.example", start),
			FailureOutcome::Counted
		);
		assert_eq!(
			breaker.record_failure_at("dead.example", start),
			FailureOutcome::Counted
		);
		assert_eq!(
			breaker.check_at("dead.example", start),
			BreakerDecision::Allow
		);
		assert_eq!(
			breaker.record_failure_at("dead.example", start),
			FailureOutcome::Opened(Duration::from_secs(60))
		);
		assert_eq!(
			breaker.check_at("dead.example", start + Duration::from_secs(10)),
			BreakerDecision::Open(Duration::from_secs(50))
		);
		assert_eq!(
			breaker.check_at("other.example", start),
			BreakerDecision::Allow
		);

		let after = start + Duration::from_secs(61);
		assert_eq!(
			breaker.check_at("dead.example", after),
			BreakerDecision::Probe
		);
		// Only one request probes at a time.
		assert!(matches!(
			breaker.check_at("dead.example", after),
			BreakerDecision::Open(_)
		));
		// A failed probe reopens with a doubled period.
		assert_eq!(
			breaker.record_failure_at("dead.example", after),
			FailureOutcome::Opened(Duration::from_secs(120))
		);
		let after = after + Duration::from_secs(121);
		assert_eq!(
			breaker.check_at("dead.example", after),
			BreakerDecision::Probe
		);
		assert_eq!(
			breaker.record_failure_at("dead.example", after),
			FailureOutcome::Opened(Duration::from_secs(240))
		);
		let after = after + Duration::from_secs(241);
		assert_eq!(
			breaker.check_at("dead.example", after),
			BreakerDecision::Probe
		);
		// Capped at max_open_secs.
		assert_eq!(
			breaker.record_failure_at("dead.example", after),
			FailureOutcome::Opened(Duration::from_secs(240))
		);
	}

	#[test]
	fn success_closes_and_resets_the_count() {
		let breaker = breaker();
		let start = Instant::now();
		for _ in 0..3 {
			breaker.record_failure_at("dead.example", start);
		}
		let after = start + Duration::from_secs(61);
		assert_eq!(
			breaker.check_at("dead.example", after),
			BreakerDecision::Probe
		);
		assert_eq!(
			breaker.record_success_at("dead.example", after + Duration::from_secs(1)),
			Some(Closed {
				blocked_for: Duration::from_secs(62),
				open_count: 1,
			})
		);
		// A success on a host that never opened is not a close.
		breaker.record_failure_at("flaky.example", after);
		assert_eq!(breaker.record_success_at("flaky.example", after), None);
		assert_eq!(
			breaker.check_at("dead.example", after),
			BreakerDecision::Allow
		);
		assert_eq!(
			breaker.record_failure_at("dead.example", after),
			FailureOutcome::Counted
		);
		assert_eq!(breaker.open_hosts(), 0);
	}

	#[test]
	fn late_failures_do_not_extend_an_open_breaker() {
		let breaker = breaker();
		let start = Instant::now();
		for _ in 0..3 {
			breaker.record_failure_at("dead.example", start);
		}
		// Requests that were already connecting when the breaker opened.
		assert_eq!(
			breaker.record_failure_at("dead.example", start + Duration::from_secs(5)),
			FailureOutcome::AlreadyOpen
		);
		assert_eq!(
			breaker.check_at("dead.example", start + Duration::from_secs(5)),
			BreakerDecision::Open(Duration::from_secs(55))
		);
	}

	#[test]
	fn rejects_invalid_config() {
		for (threshold, open, max) in [(0, 60, 600), (3, 0, 600), (3, 60, 30)] {
			assert!(ConnectBreaker::new(&ConnectBreakerConfig {
				failure_threshold: threshold,
				open_secs: open,
				max_open_secs: max,
				max_hosts: 16,
			})
			.is_err());
		}
	}
}
