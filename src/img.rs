use std::io::Cursor;
use std::time::{Duration, Instant};

use image::{AnimationDecoder, DynamicImage, GenericImage, GenericImageView, ImageEncoder};

use crate::{
	AnimStats, Encoded, ProcessError, ProcessErrorKind, ProcessOptions, ProcessStats,
	ProcessorConfig,
};

/// Header-only dimension probe (no pixel allocation). Returns None for
/// formats the `image` crate cannot guess (JXL/JP2/JXR have per-path checks).
pub(crate) fn probe_dimensions(src: &[u8]) -> Option<(u32, u32)> {
	let reader = image::ImageReader::new(std::io::Cursor::new(src))
		.with_guessed_format()
		.ok()?;
	reader.into_dimensions().ok()
}

pub(crate) fn dimensions_allowed_for(max_decode_pixels: u64, width: u64, height: u64) -> bool {
	if width == 0 || height == 0 {
		return false;
	}
	const MAX_SIDE: u64 = 32768;
	if width > MAX_SIDE || height > MAX_SIDE {
		return false;
	}
	width
		.checked_mul(height)
		.is_some_and(|pixels| pixels <= max_decode_pixels)
}

fn decode_embedded_ico_png(
	src: &[u8],
	max_decode_pixels: u64,
	max_alloc: u64,
) -> Result<DynamicImage, String> {
	if src.get(..4) != Some(&[0, 0, 1, 0]) {
		return Err("invalid ICO header".to_owned());
	}
	let count = u16::from_le_bytes([src[4], src[5]]) as usize;
	let directory_end = 6usize
		.checked_add(count.checked_mul(16).ok_or("ICO directory overflow")?)
		.ok_or("ICO directory overflow")?;
	if count == 0 || directory_end > src.len() {
		return Err("invalid ICO directory".to_owned());
	}

	let mut candidates = Vec::new();
	for index in 0..count {
		let entry = 6 + index * 16;
		let length = u32::from_le_bytes(src[entry + 8..entry + 12].try_into().unwrap()) as usize;
		let offset = u32::from_le_bytes(src[entry + 12..entry + 16].try_into().unwrap()) as usize;
		let Some(end) = offset.checked_add(length) else {
			continue;
		};
		let Some(data) = src.get(offset..end) else {
			continue;
		};
		if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
			continue;
		}
		let dimensions =
			image::ImageReader::with_format(std::io::Cursor::new(data), image::ImageFormat::Png)
				.into_dimensions();
		if let Ok((width, height)) = dimensions {
			if dimensions_allowed_for(max_decode_pixels, width as u64, height as u64) {
				candidates.push((width as u64 * height as u64, data));
			}
		}
	}
	candidates.sort_unstable_by(|left, right| right.0.cmp(&left.0));

	let mut last_error = "no supported embedded PNG".to_owned();
	for (_, data) in candidates {
		let mut reader =
			image::ImageReader::with_format(std::io::Cursor::new(data), image::ImageFormat::Png);
		let mut limits = image::Limits::default();
		limits.max_alloc = Some(max_alloc);
		reader.limits(limits);
		match reader.decode() {
			Ok(image) => return Ok(image),
			Err(error) => last_error = error.to_string(),
		}
	}
	Err(last_error)
}

fn le24(bytes: &[u8]) -> u32 {
	(bytes[0] as u32) | ((bytes[1] as u32) << 8) | ((bytes[2] as u32) << 16)
}

pub(crate) const ANIMATION_FRAMES_LIMIT: u64 = 1000;

/// `AnimationDecoder::loop_count()` を WebP の `ANIM` チャンクの loop_count に変換する。
/// WebP は 0 が無限ループ。APNG の `num_plays` / GIF の repeat はそのまま渡す
/// (gif2webp や MNG/JXL 経路と同じ扱い)。仕様上の「ループ回数」の解釈差で
/// 再生回数が ±1 ずれる可能性はあるが、0 を無限として扱う点は共通。
fn webp_loop_count(loop_count: image::metadata::LoopCount) -> u32 {
	match loop_count {
		image::metadata::LoopCount::Infinite => 0,
		image::metadata::LoopCount::Finite(n) => n.get(),
	}
}

fn webp_animation_within_budget(data: &[u8], max_decode_pixels: u64) -> Result<(), String> {
	if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
		return Ok(());
	}
	let mut offset = 12usize;
	let mut canvas_pixels = None;
	let mut frames = 0u64;
	while offset + 8 <= data.len() {
		let fourcc = &data[offset..offset + 4];
		let size = u32::from_le_bytes([
			data[offset + 4],
			data[offset + 5],
			data[offset + 6],
			data[offset + 7],
		]) as usize;
		let body = offset + 8;
		if body.checked_add(size).map_or(true, |end| end > data.len()) {
			break;
		}
		if fourcc == b"VP8X" && size >= 10 {
			let width = 1u64 + le24(&data[body + 4..body + 7]) as u64;
			let height = 1u64 + le24(&data[body + 7..body + 10]) as u64;
			canvas_pixels = Some(width.saturating_mul(height));
		}
		if fourcc == b"ANMF" && size >= 16 {
			frames += 1;
			if frames > ANIMATION_FRAMES_LIMIT {
				return Err(format!("FramesLimit {}>{}", frames, ANIMATION_FRAMES_LIMIT));
			}
			let total = canvas_pixels.unwrap_or(u64::MAX).saturating_mul(frames);
			if total > max_decode_pixels {
				return Err(format!("DecodePixels {}>{}", total, max_decode_pixels));
			}
		}
		offset = body + size + (size & 1);
	}
	Ok(())
}

/// APNG事前スキャン(`frames*canvas_pixels`予算、`webp_animation_within_budget`と同じ
/// 考え方):`image`クレートがフレームデータをデコードする前に、`IHDR`/`acTL`チャンク
/// ヘッダのみを使って過大なアニメーションを拒否する。
fn png_apng_within_budget(data: &[u8], max_decode_pixels: u64) -> Result<(), String> {
	const SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
	if !data.starts_with(&SIG) {
		return Ok(());
	}
	let mut off = 8usize;
	let mut canvas_pixels: Option<u64> = None;
	while off + 8 <= data.len() {
		let len =
			u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
		let ctype = &data[off + 4..off + 8];
		let body = off + 8;
		// 末尾のCRCのために+4。
		let end = match body.checked_add(len).and_then(|e| e.checked_add(4)) {
			Some(end) if end <= data.len() => end,
			_ => break,
		};
		if ctype == b"IHDR" && len >= 8 {
			let w = u32::from_be_bytes([data[body], data[body + 1], data[body + 2], data[body + 3]])
				as u64;
			let h = u32::from_be_bytes([
				data[body + 4],
				data[body + 5],
				data[body + 6],
				data[body + 7],
			]) as u64;
			canvas_pixels = Some(w.saturating_mul(h));
		}
		if ctype == b"acTL" && len >= 4 {
			let frames =
				u32::from_be_bytes([data[body], data[body + 1], data[body + 2], data[body + 3]])
					as u64;
			// acTLはIDAT/fdATより前に来ることが必須なので、canvas_pixels
			// (常に先頭にあるIHDR由来)はこの時点で既に判明している。
			if frames > ANIMATION_FRAMES_LIMIT {
				return Err(format!("FramesLimit {}>{}", frames, ANIMATION_FRAMES_LIMIT));
			}
			let total = canvas_pixels.unwrap_or(u64::MAX).saturating_mul(frames);
			if total > max_decode_pixels {
				return Err(format!("DecodePixels {}>{}", total, max_decode_pixels));
			}
			return Ok(());
		}
		if ctype == b"IDAT" {
			// 最初のIDATの前にacTLが無い:この方法では予算計算できないアニメーション
			// なので、通常のAPNG/PNGデコード経路に任せる。
			break;
		}
		off = end;
	}
	Ok(())
}

fn png_bit_depth(data: &[u8]) -> Option<u8> {
	const SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
	if data.len() < 25
		|| !data.starts_with(&SIG)
		|| u32::from_be_bytes(data[8..12].try_into().ok()?) != 13
		|| &data[12..16] != b"IHDR"
	{
		return None;
	}
	Some(data[24])
}

fn normalize_16bit_apng(data: &[u8]) -> Result<Vec<u8>, String> {
	let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
	decoder.set_transformations(png::Transformations::normalize_to_color8());
	let mut reader = decoder.read_info().map_err(|error| error.to_string())?;
	let animation = reader
		.info()
		.animation_control
		.ok_or_else(|| "missing animation control".to_owned())?;
	let separate_default_image = reader.info().frame_control.is_none();
	let total_images = animation
		.num_frames
		.checked_add(u32::from(separate_default_image))
		.ok_or_else(|| "frame count overflow".to_owned())?;
	let (color_type, bit_depth) = reader.output_color_type();
	if bit_depth != png::BitDepth::Eight {
		return Err(format!("unexpected output bit depth: {bit_depth:?}"));
	}
	let width = reader.info().width;
	let height = reader.info().height;
	let mut frame_buf = vec![
		0;
		reader
			.output_buffer_size()
			.ok_or_else(|| "frame buffer size overflow".to_owned())?
	];
	let mut normalized = Vec::new();
	{
		let mut encoder = png::Encoder::new(&mut normalized, width, height);
		encoder.set_color(color_type);
		encoder.set_depth(png::BitDepth::Eight);
		encoder
			.set_animated(animation.num_frames, animation.num_plays)
			.map_err(|error| error.to_string())?;
		encoder
			.set_sep_def_img(separate_default_image)
			.map_err(|error| error.to_string())?;
		let mut writer = encoder.write_header().map_err(|error| error.to_string())?;

		for image_index in 0..total_images {
			let output = reader
				.next_frame(&mut frame_buf)
				.map_err(|error| format!("frame {image_index}: {error}"))?;
			if let Some(control) = reader.info().frame_control {
				writer
					.reset_frame_position()
					.and_then(|_| writer.set_frame_dimension(control.width, control.height))
					.and_then(|_| writer.set_frame_position(control.x_offset, control.y_offset))
					.and_then(|_| writer.set_frame_delay(control.delay_num, control.delay_den))
					.and_then(|_| writer.set_blend_op(control.blend_op))
					.and_then(|_| writer.set_dispose_op(control.dispose_op))
					.map_err(|error| format!("frame {image_index} control: {error}"))?;
			}
			writer
				.write_image_data(&frame_buf[..output.buffer_size()])
				.map_err(|error| format!("frame {image_index} encode: {error}"))?;
		}
		writer.finish().map_err(|error| error.to_string())?;
	}
	Ok(normalized)
}

/// GIF事前スキャン:画像ディスクリプタの矩形合計をデコーダが実際に確保する
/// ピクセル数とみなし、論理画面を超える矩形は仕様上不正なので即座に拒否する
/// (`gif`/`image` クレートは `check_frame_consistency` の既定が false で矩形を検証しない)。
/// `webp_animation_within_budget` / `png_apng_within_budget` と同じ考え方。
fn gif_animation_within_budget(data: &[u8], max_decode_pixels: u64) -> Result<(), String> {
	if data.len() < 13 || !(data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
		return Ok(());
	}
	let packed = data[10];
	let mut off = 13usize;
	if packed & 0x80 != 0 {
		let gct_bytes = (2usize << (packed & 0x07)) * 3;
		off = match off.checked_add(gct_bytes) {
			Some(off) if off <= data.len() => off,
			_ => return Ok(()),
		};
	}
	let mut frames = 0u64;
	// 実際にデコーダが確保する量(image descriptor 矩形面積の総和)。
	let mut decoded_pixels = 0u64;
	loop {
		let Some(&tag) = data.get(off) else {
			return Ok(());
		};
		match tag {
			0x21 => {
				// 拡張ブロック:introducer+ラベル、その後に長さ前置きのサブブロックが
				// ゼロ長ブロックで終端される。
				off += 2;
				loop {
					let Some(&block_size) = data.get(off) else {
						return Ok(());
					};
					off += 1;
					if block_size == 0 {
						break;
					}
					off = match off.checked_add(block_size as usize) {
						Some(off) if off <= data.len() => off,
						_ => return Ok(()),
					};
				}
			}
			0x2C => {
				// 画像ディスクリプタ:これが1フレーム。
				frames += 1;
				if frames > ANIMATION_FRAMES_LIMIT {
					return Err(format!("FramesLimit {}>{}", frames, ANIMATION_FRAMES_LIMIT));
				}
				if off + 10 > data.len() {
					return Ok(());
				}
				// Image Descriptor: tag(1) + Left(2) + Top(2) + Width(2) + Height(2) + Packed(1)。
				// gif/image クレートは矩形が論理画面内であることを検証しない
				// (check_frame_consistency の既定は false) ため、ここで明示的に拒否する。
				let rect_w = u16::from_le_bytes([data[off + 5], data[off + 6]]) as u64;
				let rect_h = u16::from_le_bytes([data[off + 7], data[off + 8]]) as u64;
				let (screen_w, screen_h) = (
					u16::from_le_bytes([data[6], data[7]]) as u64,
					u16::from_le_bytes([data[8], data[9]]) as u64,
				);
				if rect_w > screen_w || rect_h > screen_h {
					return Err(format!(
						"FrameRect {}x{} exceeds screen {}x{}",
						rect_w, rect_h, screen_w, screen_h
					));
				}
				// デコーダは各フレームでこの矩形サイズのバッファを確保し、
				// encode_anim がフレーム数上限まで蓄積するため、総和で予算判定する
				// (webp/png の予算と同じ考え方)。
				decoded_pixels = decoded_pixels.saturating_add(rect_w.saturating_mul(rect_h));
				if decoded_pixels > max_decode_pixels {
					return Err(format!(
						"DecodePixels {}>{}",
						decoded_pixels, max_decode_pixels
					));
				}
				let local_packed = data[off + 9];
				off += 10;
				if local_packed & 0x80 != 0 {
					let lct_bytes = (2usize << (local_packed & 0x07)) * 3;
					off = match off.checked_add(lct_bytes) {
						Some(off) if off <= data.len() => off,
						_ => return Ok(()),
					};
				}
				// LZW最小コードサイズ、その後に長さ前置きの画像サブブロック。
				off += 1;
				loop {
					let Some(&block_size) = data.get(off) else {
						return Ok(());
					};
					off += 1;
					if block_size == 0 {
						break;
					}
					off = match off.checked_add(block_size as usize) {
						Some(off) if off <= data.len() => off,
						_ => return Ok(()),
					};
				}
			}
			_ => return Ok(()), // トレーラー(0x3B)または想定外のタグ:ここで停止。
		}
	}
}

/// フェーズ計測。`f` の実行時間を `acc` に加算する。
fn timed<T>(acc: &mut Duration, f: impl FnOnce() -> T) -> T {
	let start = Instant::now();
	let result = f();
	*acc += start.elapsed();
	result
}

fn decode_limit_error(width: u64, height: u64) -> ProcessError {
	ProcessError::coded(
		ProcessErrorKind::DecodeLimit,
		format!("DecodeDimensions {}x{} over limit", width, height),
		"DecodeLimit",
	)
}

/// 事前スキャンのエラーを分類する。上限超過はDecodeLimit、それ以外はDecode。
fn budget_error(error: &str, message: String, code: &'static str) -> ProcessError {
	let kind = if error.contains("FramesLimit") || error.contains("DecodePixels") {
		ProcessErrorKind::DecodeLimit
	} else {
		ProcessErrorKind::Decode
	};
	ProcessError::coded(kind, message, code)
}

fn frames_limit_error() -> ProcessError {
	let message = format!("FramesLimit {}", ANIMATION_FRAMES_LIMIT);
	ProcessError::coded(ProcessErrorKind::DecodeLimit, message, "FramesLimit")
}

fn resize_error() -> ProcessError {
	ProcessError::coded(ProcessErrorKind::Internal, "resize failed", "Internal")
}

fn jxl_error(e: impl std::fmt::Debug) -> ProcessError {
	ProcessError::coded(
		ProcessErrorKind::Decode,
		format!("JpegXL Error:{:?}", e),
		"JpegXLError",
	)
}

pub(crate) fn image_size_hint(opts: &ProcessOptions, cfg: &ProcessorConfig) -> (u32, u32) {
	const WEBP_MAX_DIMENSION: u32 = 16383;
	let (mut width, mut height) = if opts.emoji {
		(WEBP_MAX_DIMENSION, 128)
	} else if opts.avatar {
		(WEBP_MAX_DIMENSION, 320)
	} else if opts.r#static {
		(498, 422)
	} else if opts.preview {
		(200, 200)
	} else if opts.badge {
		(96, 96)
	} else {
		(cfg.max_pixels, cfg.max_pixels)
	};
	if let Some(w) = opts.width {
		width = w;
	}
	if let Some(h) = opts.height {
		height = h;
	}
	(width, height)
}

/// WebP 可逆圧縮がネイティブに扱える形式かを判定する。
/// WebP 可逆圧縮は 8bit RGB/RGBA のみをサポートしている。
fn is_webp_lossless_compatible(img: &DynamicImage) -> bool {
	matches!(
		img,
		DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_)
	)
}

/// ビット深度や色空間を維持したままリサイズする。
/// WebP 可逆圧縮に対応していない入力を PNG で出力する際に使う。
fn resize_lossless(
	img: DynamicImage,
	opts: &ProcessOptions,
	cfg: &ProcessorConfig,
) -> Option<DynamicImage> {
	let (width, height) = image_size_hint(opts, cfg);
	let max_width = width.min(img.width());
	let max_height = height.min(img.height());
	if img.dimensions() == (max_width, max_height) {
		return Some(img);
	}
	let filter = cfg.filter_type.into();
	Some(img.resize(max_width, max_height, filter))
}

fn webp_config(opts: &ProcessOptions, cfg: &ProcessorConfig) -> webp::WebPConfig {
	let mut config = webp::WebPConfig::new().unwrap();
	config.quality = opts.webp_quality.unwrap_or(cfg.webp_quality);
	config.method = cfg.webp_method;
	if opts.lossless {
		config.lossless = 1;
		config.alpha_compression = 0;
	}
	config
}

pub(crate) fn resize(
	img: DynamicImage,
	opts: &ProcessOptions,
	cfg: &ProcessorConfig,
) -> Option<DynamicImage> {
	let (width, height) = image_size_hint(opts, cfg);
	if opts.badge {
		let img = if img.dimensions() == (width, height) {
			img
		} else {
			resize_inner(img, width, height, cfg.filter_type.into())?
		};
		let img = img.into_luma8();
		let mut canvas = image::GrayAlphaImage::new(width, height);
		let x_start = (width - img.width()) / 2;
		let y_start = (height - img.height()) / 2;
		let mut sub_canvas = canvas.sub_image(x_start, y_start, width - x_start, height - y_start);
		for (y, rows) in img.rows().enumerate() {
			for (x, p) in rows.enumerate() {
				let p: image::LumaA<u8> = [p.0[0], p.0[0]].into();
				sub_canvas.put_pixel(x as u32, y as u32, p);
			}
		}
		return Some(DynamicImage::ImageLumaA8(canvas));
	}
	let max_width = width.min(img.width());
	let max_height = height.min(img.height());
	let filter = cfg.filter_type.into();
	if img.dimensions() == (max_width, max_height) {
		return Some(img);
	}
	resize_inner(img, max_width, max_height, filter)
}

pub(crate) fn exif_rotate(src: &[u8], img: DynamicImage) -> DynamicImage {
	let exifreader = rexif::parse_buffer_quiet(src);
	if let Ok(exif) = exifreader.0 {
		for e in exif.entries {
			if e.tag == rexif::ExifTag::Orientation {
				return match e.value.to_i64(0).unwrap_or(0) {
					2 => img.fliph(),
					3 => img.rotate180(),
					4 => img.flipv(),
					5 => img.rotate90().fliph(),
					6 => img.rotate90(),
					7 => img.rotate270().fliph(),
					8 => img.rotate270(),
					_ => img,
				};
			}
		}
	}
	img
}

pub(crate) type Codec = Result<image::ImageFormat, Option<image::ImageError>>;

/// 先頭バイトから形式を推定する。判定できず`Content-Type`がTGAならTGAとして扱う。
pub(crate) fn guess_codec(src: &[u8], content_type: Option<&str>) -> Codec {
	let codec = image::guess_format(src).map_err(Some);
	if codec.is_err() {
		if let Some("image/x-targa" | "image/x-tga") = content_type {
			return Ok(image::ImageFormat::Tga);
		}
	}
	codec
}

/// 1回の変換処理。入力・設定と、計測値を持ち回る。
pub(crate) struct Job<'a> {
	pub(crate) src: &'a [u8],
	pub(crate) opts: &'a ProcessOptions,
	pub(crate) cfg: &'a ProcessorConfig,
	pub(crate) codec: Codec,
	pub(crate) stats: ProcessStats,
}

type Output = Result<Encoded, ProcessError>;

impl<'a> Job<'a> {
	pub(crate) fn new(
		src: &'a [u8],
		opts: &'a ProcessOptions,
		cfg: &'a ProcessorConfig,
		codec: Codec,
	) -> Self {
		Self {
			src,
			opts,
			cfg,
			codec,
			stats: ProcessStats::default(),
		}
	}

	fn content_type(&self) -> Option<&'a str> {
		self.opts.content_type_hint.as_deref()
	}

	pub(crate) fn encode_img(&mut self) -> Output {
		let max_decode_pixels = self.cfg.max_decode_pixels;
		if self.codec.is_err() && crate::mng::is_mng_or_jng(self.src) {
			return self.encode_mng();
		}
		#[cfg(feature = "vips")]
		if self.codec.is_err() && libvips_dep::is_vips(self.src) {
			let src = self.src;
			let decoded = timed(&mut self.stats.decode, || {
				libvips_dep::decode(src, max_decode_pixels)
			});
			return match decoded {
				Ok(img) => self.response_img(img, None),
				Err(error) => Err(ProcessError::coded(
					ProcessErrorKind::Decode,
					format!("VIPS Error:{error}"),
					"VIPSError",
				)),
			};
		}
		if let Ok(codec) = self.codec {
			if let Ok((width, height)) =
				image::ImageReader::with_format(Cursor::new(self.src), codec).into_dimensions()
			{
				if !dimensions_allowed_for(max_decode_pixels, width as u64, height as u64) {
					return Err(decode_limit_error(width as u64, height as u64));
				}
			}
		}
		let icc = match self.codec {
			Ok(codec) => crate::color::extract_raster_icc(self.src, codec),
			Err(_) => None,
		};
		let codec = match &self.codec {
			Ok(codec) => *codec,
			Err(e) => {
				// image クレートで判定できない形式は、static・badge でも形式ごとの経路で
				// 処理する (各経路が先頭フレームのみの処理などを扱う)。
				return match self.content_type() {
					Some("image/jxl") => self.encode_jxl(),
					#[cfg(feature = "avif-decoder")]
					Some("image/avif") => self.encode_avif_seq(),
					Some("image/jp2") => self.encode_jp2(),
					Some("image/jxr") => self.encode_jxr(),
					#[cfg(feature = "heic")]
					Some("image/heic") => self.encode_heic(),
					Some("application/pdf") => self.encode_pdf(),
					// 形式が分からない入力は、従来どおり encode_single のエラーを返す。
					_ if self.opts.r#static || self.opts.badge => self.encode_single(icc),
					_ => Err(ProcessError::coded(
						ProcessErrorKind::Unsupported,
						format!("CodecError:{:?}", e),
						"CodecError",
					)),
				};
			}
		};
		if self.opts.r#static {
			return self.encode_single(icc);
		}
		if self.opts.badge {
			return self.encode_single(icc);
		}
		match codec {
			image::ImageFormat::Jpeg => {
				// CMYK の ICC プロファイル付き JPEG は、encode_single の専用経路で変換する。
				// lossless 指定時も encode_single で読む。turbojpeg はグレースケールも
				// RGB に展開するため、色空間とプロファイルを保てないため。
				if self.opts.lossless || icc.as_deref().is_some_and(crate::color::is_cmyk_profile) {
					return self.encode_single(icc);
				}
				let src = self.src;
				let img: Result<image::RgbImage, _> =
					timed(&mut self.stats.decode, || turbojpeg::decompress_image(src));
				match img {
					Ok(img) => self.response_img(DynamicImage::ImageRgb8(img), icc),
					Err(_) => self.encode_single(icc),
				}
			}
			image::ImageFormat::Png => {
				let decoder = match image::codecs::png::PngDecoder::new(Cursor::new(self.src)) {
					Ok(decoder) => decoder,
					Err(_) => return self.encode_single(icc),
				};
				if !decoder.is_apng().unwrap_or(false) {
					return self.encode_single(icc);
				}
				if let Err(e) = png_apng_within_budget(self.src, max_decode_pixels) {
					return Err(budget_error(&e, format!("ApngAnim {}", e), "ApngAnim"));
				}
				let normalized = if png_bit_depth(self.src) == Some(16) {
					match normalize_16bit_apng(self.src) {
						Ok(data) => Some(data),
						Err(error) => {
							return Err(ProcessError::coded(
								ProcessErrorKind::Decode,
								format!("ApngNormalize {error}"),
								"ApngNormalize",
							));
						}
					}
				} else {
					None
				};
				let decode_bytes = normalized.as_deref().unwrap_or(self.src);
				let decoder = match image::codecs::png::PngDecoder::new(Cursor::new(decode_bytes)) {
					Ok(decoder) => decoder,
					Err(_) => return self.encode_single(icc),
				};
				match decoder.apng() {
					Ok(frames) => {
						let loop_count = webp_loop_count(frames.loop_count());
						self.encode_anim(frames.into_frames(), loop_count, icc)
					}
					Err(_) => self.encode_single(icc),
				}
			}
			image::ImageFormat::Gif => {
				if let Err(e) = gif_animation_within_budget(self.src, max_decode_pixels) {
					return Err(budget_error(&e, format!("GifAnim {}", e), "GifAnim"));
				}
				match image::codecs::gif::GifDecoder::new(Cursor::new(self.src)) {
					Ok(a) => {
						let loop_count = webp_loop_count(a.loop_count());
						self.encode_anim(a.into_frames(), loop_count, icc)
					}
					Err(_) => self.encode_single(icc),
				}
			}
			image::ImageFormat::WebP => {
				let a = match image::codecs::webp::WebPDecoder::new(Cursor::new(self.src)) {
					Ok(a) => a,
					Err(_) => return self.encode_single(icc),
				};
				if a.has_animation() {
					if let Err(e) = webp_animation_within_budget(self.src, max_decode_pixels) {
						return Err(budget_error(&e, format!("WebPAnim {}", e), "WebPAnim"));
					}
					let decoder = webp::AnimDecoder::new(self.src);
					if let Ok(mut dec) = decoder.decode() {
						let mut offset = 0;
						let mut frames = vec![];
						dec.sort_by_time_stamp();
						for frame in dec.into_iter() {
							if frames.len() >= ANIMATION_FRAMES_LIMIT as usize {
								return Err(frames_limit_error());
							}
							let img = if frame.get_layout().is_alpha() {
								let Some(image) = image::ImageBuffer::from_raw(
									frame.width(),
									frame.height(),
									frame.get_image().to_owned(),
								) else {
									continue;
								};
								image
							} else {
								let Some(image) = image::ImageBuffer::from_raw(
									frame.width(),
									frame.height(),
									frame.get_image().to_owned(),
								) else {
									continue;
								};
								DynamicImage::ImageRgb8(image).into_rgba8()
							};
							let delay = frame.get_time_ms() - offset;
							offset = frame.get_time_ms();
							if delay < 0 {
								continue;
							}
							let delay = Duration::from_millis(delay as u64);
							let delay = image::Delay::from_saturating_duration(delay);
							let frame = image::Frame::from_parts(img, 0, 0, delay);
							frames.push(Ok(frame));
						}
						let frames = image::Frames::new(Box::new(frames.into_iter()));
						self.encode_anim(frames, dec.loop_count, icc)
					} else {
						let loop_count = webp_loop_count(a.loop_count());
						self.encode_anim(a.into_frames(), loop_count, icc)
					}
				} else {
					self.encode_single(icc)
				}
			}
			#[cfg(feature = "avif-decoder")]
			image::ImageFormat::Avif => self.encode_avif_seq(),
			_ => self.encode_single(icc),
		}
	}

	fn encode_jp2(&mut self) -> Output {
		let max_decode_pixels = self.cfg.max_decode_pixels;
		let dimensions = jpeg2k::DumpImage::from_bytes(self.src)
			.ok()
			.map(|dump| (dump.img.width(), dump.img.height()));
		if let Some((width, height)) = dimensions {
			if !dimensions_allowed_for(max_decode_pixels, width as u64, height as u64) {
				return Err(decode_limit_error(width as u64, height as u64));
			}
		}
		let src = self.src;
		let img = timed(&mut self.stats.decode, || {
			let img = jpeg2k::Image::from_bytes(src).map(|img| DynamicImage::try_from(&img));
			img.map(|r| r.map_err(|e| e.to_string()))
				.map_err(|e| e.to_string())
				.unwrap_or_else(Err)
		});
		match img {
			Ok(img) => self.response_img(img, None),
			Err(e) => Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				format!("Jpeg2000 Error:{:?}", e),
				"Jpeg2000 Error",
			)),
		}
	}

	fn encode_jxr(&mut self) -> Output {
		fn decode_jxr(
			src_bytes: &[u8],
			max_decode_pixels: u64,
		) -> Result<Result<DynamicImage, String>, jpegxr::JXRError> {
			use jpegxr::{ImageDecode, PixelInfo};
			let mut decoder = ImageDecode::with_reader(Cursor::new(src_bytes))?;
			let (width, height) = decoder.get_size()?;
			if !dimensions_allowed_for(max_decode_pixels, width as u64, height as u64) {
				return Ok(Err(format!(
					"DecodeDimensions {}x{} over limit",
					width, height
				)));
			}
			let info = PixelInfo::from_format(decoder.get_pixel_format()?);
			let stride = width as usize * info.bits_per_pixel() / 8;
			let size = stride * height as usize;
			let mut buffer = vec![0u8; size];
			decoder.alpha_mode(info.has_alpha());
			decoder.copy_all(&mut buffer, stride)?;
			let img = jpegxr_img(width as u32, height as u32, stride, buffer, info.format());
			Ok(img.ok_or_else(|| {
				format!(
					"color_format={:?}&bgr={}&channels={}&format={:?}",
					info.color_format(),
					info.bgr(),
					info.channels(),
					info.format()
				)
			}))
		}
		let src = self.src;
		let max_decode_pixels = self.cfg.max_decode_pixels;
		let decoded = timed(&mut self.stats.decode, || {
			decode_jxr(src, max_decode_pixels)
		});
		match decoded {
			Ok(Ok(img)) => self.response_img(img, None),
			Ok(Err(e)) => {
				let kind = if e.starts_with("DecodeDimensions") {
					ProcessErrorKind::DecodeLimit
				} else {
					ProcessErrorKind::Decode
				};
				Err(ProcessError::coded(
					kind,
					format!("JpegXR decode pixels {:?}", e),
					"JpegXR decode pixels",
				))
			}
			Err(e) => Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				format!("JpegXR decode bytes {:?}", e),
				"JpegXR decode bytes",
			)),
		}
	}

	#[cfg(feature = "heic")]
	fn encode_heic(&mut self) -> Output {
		let decode_options = heic_rs::DecodeOptions {
			max_pixels: Some(64 * 1024 * 1024),
			threads: Some(1),
			layout: heic_rs::PixelLayout::Rgba8,
			..Default::default()
		};
		let decoded_img = heic_rs::decode(self.src, &decode_options);
		let img = match decoded_img {
			Ok(img) => {
				let buf = match img.layout {
					heic_rs::PixelLayout::Rgba8 => {
						image::RgbaImage::from_raw(img.width, img.height, img.data)
							.map(DynamicImage::ImageRgba8)
					}
					_ => image::RgbImage::from_raw(img.width, img.height, img.data)
						.map(DynamicImage::ImageRgb8),
				};
				match buf {
					Some(img) => img,
					None => {
						return Err(ProcessError::coded(
							ProcessErrorKind::Decode,
							"Invalid HEIC pixel buffer",
							"Invalid HEIC pixel buffer",
						));
					}
				}
			}
			Err(e) => {
				return Err(ProcessError::coded(
					ProcessErrorKind::Decode,
					format!("HEIC Error:{:?}", e),
					"HEIC Error",
				));
			}
		};
		self.response_img(img, None)
	}

	fn encode_pdf(&mut self) -> Output {
		fn decode_pdf(src_bytes: &[u8]) -> Result<DynamicImage, String> {
			use hayro::hayro_interpret::InterpreterSettings;
			use hayro::hayro_syntax::Pdf;
			use hayro::{render, RenderCache, RenderSettings};

			const MAX_RENDER_DIMENSION: f32 = 2000.0;

			let pdf = Pdf::new(src_bytes.to_vec()).map_err(|e| format!("{e:?}"))?;
			let page = pdf.pages().first().ok_or("PDF has no pages")?;

			let (width, height) = page.render_dimensions();
			let longest = width.max(height);

			if !longest.is_finite() || longest <= 0.0 {
				return Err("Invalid PDF page dimensions".to_owned());
			}

			let scale = (MAX_RENDER_DIMENSION / longest).min(1.0);
			let settings = RenderSettings {
				x_scale: scale,
				y_scale: scale,
				..Default::default()
			};

			let cache = RenderCache::new();
			let interpreter_settings = InterpreterSettings::default();
			let pixmap = render(page, &cache, &interpreter_settings, &settings);
			let width = pixmap.width() as u32;
			let height = pixmap.height() as u32;
			let rgba = pixmap
				.take_unpremultiplied()
				.into_iter()
				.flat_map(|pixel| pixel.to_u8_array())
				.collect::<Vec<u8>>();

			let image = image::RgbaImage::from_raw(width, height, rgba)
				.ok_or("Invalid PDF pixel buffer")?;

			Ok(DynamicImage::ImageRgba8(image))
		}

		let src = self.src;
		let img = timed(&mut self.stats.decode, || decode_pdf(src));

		match img {
			Ok(img) => self.response_img(img, None),
			Err(e) => Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				format!("PDF Error:{:?}", e),
				"PDF Error",
			)),
		}
	}

	fn encode_jxl(&mut self) -> Output {
		let max_decode_pixels = self.cfg.max_decode_pixels;
		let src = self.src;
		let image = timed(&mut self.stats.decode, || {
			jxl_oxide::JxlImage::builder().read(Cursor::new(src))
		});
		let mut image = image.map_err(jxl_error)?;

		let has_black = image.pixel_format().has_black();
		if has_black || !self.opts.lossless {
			image.request_color_encoding(jxl_oxide::EnumColourEncoding::srgb(
				jxl_oxide::RenderingIntent::Relative,
			));
		}
		// 可逆出力では色変換せず、レンダリング結果を説明する ICC プロファイルを
		// そのまま転送する。CMYK (has_black) は WebP で表現できないため変換する。
		let icc = if self.opts.lossless && !has_black {
			Some(image.rendered_icc())
		} else {
			None
		};

		let (width, height) = (image.width(), image.height());
		if !dimensions_allowed_for(max_decode_pixels, width as u64, height as u64) {
			return Err(decode_limit_error(width as u64, height as u64));
		}

		let keyframes = image.num_loaded_keyframes();
		let animated = image.image_header().metadata.animation.is_some() && keyframes > 1;
		// static・badge では先頭のフレームの静止画にする (ほかのアニメーション形式と同じ)。
		// 先頭のフレームは読み込み済みなので、途中で切れたファイルでも静止画にできる。
		let first_frame_only = self.opts.r#static || self.opts.badge;
		if animated && !first_frame_only && !image.is_loading_done() {
			return Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				"JpegXLTruncated",
				"JpegXLTruncated",
			));
		}

		if !animated || first_frame_only {
			let render = timed(&mut self.stats.decode, || image.render_frame(0));
			let render = render.map_err(jxl_error)?;
			let img = jxl_render_to_image(&render).ok_or_else(|| {
				ProcessError::coded(
					ProcessErrorKind::Decode,
					"JpegXLUnsupportedPixelFormat",
					"JpegXLUnsupportedPixelFormat",
				)
			})?;
			return self.response_img(img, icc);
		}

		let canvas_pixels = (width as u64).saturating_mul(height as u64);
		let frame_count = keyframes as u64;
		if frame_count > ANIMATION_FRAMES_LIMIT {
			return Err(ProcessError::coded(
				ProcessErrorKind::DecodeLimit,
				format!("FramesLimit {}>{}", frame_count, ANIMATION_FRAMES_LIMIT),
				"FramesLimit",
			));
		}
		let total_pixels = canvas_pixels.saturating_mul(frame_count);
		if total_pixels > max_decode_pixels {
			return Err(ProcessError::coded(
				ProcessErrorKind::DecodeLimit,
				format!("DecodePixels {}>{}", total_pixels, max_decode_pixels),
				"DecodePixels",
			));
		}

		let anim = image.image_header().metadata.animation.as_ref().unwrap();
		let tps_num = (anim.tps_numerator as u64).max(1);
		let tps_den = anim.tps_denominator as u64;
		let loop_count = anim.num_loops;
		let mut collected: Vec<Result<image::Frame, image::ImageError>> =
			Vec::with_capacity(keyframes.min(ANIMATION_FRAMES_LIMIT as usize));
		let mut cumulative_ticks = 0u64;
		let mut emitted_ms = 0u64;

		for keyframe in 0..keyframes {
			if collected.len() >= ANIMATION_FRAMES_LIMIT as usize {
				return Err(frames_limit_error());
			}

			let render = timed(&mut self.stats.decode, || image.render_frame(keyframe));
			let render = render.map_err(jxl_error)?;
			let img = jxl_render_to_image(&render).ok_or_else(|| {
				ProcessError::coded(
					ProcessErrorKind::Decode,
					"JpegXLUnsupportedPixelFormat",
					"JpegXLUnsupportedPixelFormat",
				)
			})?;
			cumulative_ticks = cumulative_ticks.saturating_add(render.duration() as u64);
			let cumulative_ms = cumulative_ticks
				.saturating_mul(tps_den)
				.saturating_mul(1000)
				/ tps_num;
			let dur_ms = cumulative_ms.saturating_sub(emitted_ms);
			emitted_ms = cumulative_ms;
			let delay = image::Delay::from_saturating_duration(Duration::from_millis(dur_ms));
			collected.push(Ok(image::Frame::from_parts(img.into_rgba8(), 0, 0, delay)));
		}

		if collected.is_empty() {
			return Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				"NoAvailableFrames",
				"NoAvailableFrames",
			));
		}

		let frames = image::Frames::new(Box::new(collected.into_iter()));
		self.encode_anim(frames, loop_count, icc)
	}

	#[cfg(feature = "avif-decoder")]
	fn encode_avif_seq(&mut self) -> Output {
		let first_frame_only = self.opts.r#static || self.opts.badge;
		let src = self.src;
		let max_decode_pixels = self.cfg.max_decode_pixels;
		let seq = timed(&mut self.stats.decode, || {
			crate::avif_seq::decode(
				src,
				max_decode_pixels,
				ANIMATION_FRAMES_LIMIT,
				first_frame_only,
			)
		});
		let seq = match seq {
			Ok(Some(seq)) => seq,
			Ok(None) => {
				let decoded = timed(&mut self.stats.decode, || {
					image::load_from_memory_with_format(src, image::ImageFormat::Avif)
				});
				let icc = crate::color::extract_raster_icc(src, image::ImageFormat::Avif);
				return match decoded {
					Ok(img) => self.response_img(img, icc),
					Err(error) => Err(ProcessError::coded(
						ProcessErrorKind::Decode,
						format!("DecodeError_{:?}", error),
						"AvifError",
					)),
				};
			}
			Err(error) => {
				return Err(ProcessError::coded(
					ProcessErrorKind::Decode,
					format!("AvifSeq {}", error),
					"AvifError",
				));
			}
		};
		if first_frame_only || seq.frames.len() == 1 {
			let Some(frame) = seq.frames.into_iter().next() else {
				return Err(ProcessError::coded(
					ProcessErrorKind::Decode,
					"NoAvailableFrames",
					"AvifError",
				));
			};
			return self.response_img(DynamicImage::ImageRgba8(frame.image), None);
		}
		let frames = seq.frames.into_iter().map(|frame| {
			let delay =
				image::Delay::from_saturating_duration(Duration::from_millis(frame.duration_ms));
			Ok(image::Frame::from_parts(frame.image, 0, 0, delay))
		});
		self.encode_anim(image::Frames::new(Box::new(frames)), 0, None)
	}

	fn encode_mng(&mut self) -> Output {
		let first_frame_only = self.opts.r#static || self.opts.badge;
		let src = self.src;
		let max_decode_pixels = self.cfg.max_decode_pixels;
		let anim = timed(&mut self.stats.decode, || {
			crate::mng::decode(
				src,
				max_decode_pixels,
				ANIMATION_FRAMES_LIMIT,
				first_frame_only,
			)
		});
		let anim = match anim {
			Ok(anim) => anim,
			Err(error) => {
				return Err(ProcessError::coded(
					ProcessErrorKind::Decode,
					format!("MngAnim {}", error),
					"MngError",
				));
			}
		};
		if first_frame_only || anim.frames.len() == 1 {
			if let Some(frame) = anim.frames.into_iter().next() {
				return self.response_img(DynamicImage::ImageRgba8(frame.into_buffer()), None);
			}
			return Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				"NoAvailableFrames",
				"MngError",
			));
		}
		let loop_count = anim.loop_count;
		let frames = image::Frames::new(Box::new(anim.frames.into_iter().map(Ok)));
		self.encode_anim(frames, loop_count, None)
	}

	pub(crate) fn encode_anim(
		&mut self,
		frames: image::Frames,
		loop_count: u32,
		icc: Option<Vec<u8>>,
	) -> Output {
		let start = Instant::now();
		let result = self.encode_anim_inner(frames, loop_count, icc);
		self.stats.encode += start.elapsed();
		result
	}

	fn encode_anim_inner(
		&mut self,
		frames: image::Frames,
		loop_count: u32,
		icc: Option<Vec<u8>>,
	) -> Output {
		// アニメーションは RGBA フレームへ展開されるため、Gray ICC を
		// そのまま RGB WebP に転送できない。sRGB 化した画素を可逆圧縮する。
		let mut icc = icc;
		let gray_icc =
			if self.opts.lossless && icc.as_deref().is_some_and(crate::color::is_gray_profile) {
				icc.take()
			} else {
				None
			};
		// AVIF は image crate 0.25 でアニメーションエンコード未対応のため、
		// アニメーション入力は WebP アニメーションで出力する。
		let conf = webp_config(self.opts, self.cfg);
		let mut size: Option<(u32, u32)> = None;
		let mut encoder = None;
		let mut available_frames: u32 = 0;
		let mut err = None;
		let mut timestamp: i32 = 0;
		{
			const FRAMES_LIMIT: u32 = ANIMATION_FRAMES_LIMIT as u32;
			let mut frame_index: u32 = 0;
			for frame in frames {
				if frame_index >= FRAMES_LIMIT {
					return Err(frames_limit_error());
				}
				frame_index += 1;
				if let Ok(frame) = frame {
					// libwebpのタイムスタンプはフレームの表示開始時刻
					let start = timestamp;
					timestamp += Duration::from(frame.delay()).as_millis() as i32;
					let img = DynamicImage::ImageRgba8(frame.into_buffer());
					let img = match gray_icc.as_deref() {
						Some(profile) => {
							crate::color::convert_to_srgb(img, profile).map_err(|_| {
								ProcessError::new(
									ProcessErrorKind::Decode,
									"Gray ICC to sRGB conversion failed",
								)
							})?
						}
						None => img,
					};
					let img = if !self.opts.lossless {
						match icc.as_deref() {
							Some(profile) => crate::color::convert_to_srgb(img, profile)
								.unwrap_or_else(|img| img),
							None => img,
						}
					} else {
						img
					};
					let img = resize(img, self.opts, self.cfg).ok_or_else(resize_error)?;
					if let Some(size) = size {
						if size.0 == img.width() && size.1 == img.height() {
							//ok
						} else {
							continue;
						}
					} else {
						size = Some((img.width(), img.height()));
						encoder = Some({
							let mut encoder =
								webp::AnimEncoder::new(img.width(), img.height(), &conf);
							// WebP の loop_count は u16。範囲外は libwebp が拒否して
							// AnimEncoder::encode() が panic するため、ここで飽和させる。
							encoder.set_loop_count(loop_count.min(u16::MAX as u32) as i32);
							encoder
						});
					}
					let aframe = image_to_frame(&img, start);
					if let Ok(aframe) = aframe {
						if let Some(encoder) = encoder.as_mut() {
							let res = encoder.add_frame(aframe);
							if let Err(e) = res {
								err = Some(e);
							} else {
								available_frames += 1;
							}
						}
					}
				} else {
					break;
				}
			}
		}
		if size.is_none() || encoder.is_none() {
			return Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				"NoAvailableFrames0",
				"NoAvailableFrames0",
			));
		};
		if available_frames == 0 || encoder.is_none() {
			return Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				"NoAvailableFrames",
				"NoAvailableFrames",
			));
		};
		let mut buf = encoder.unwrap().encode().to_vec();
		set_last_anmf_duration(&mut buf, timestamp.max(0) as u32);
		if self.opts.lossless {
			if let Some(profile) = icc.as_deref() {
				buf = crate::color::embed_webp_icc(&buf, profile).ok_or_else(|| {
					ProcessError::new(
						ProcessErrorKind::Unsupported,
						"Cannot preserve ICC profile in RGB WebP output",
					)
				})?;
			}
		}
		self.stats.anim = Some(AnimStats {
			frames: available_frames,
			in_bytes: self.src.len(),
			out_bytes: buf.len(),
		});
		tracing::debug!(
			frames = available_frames as u64,
			in_bytes = self.src.len() as u64,
			out_bytes = buf.len() as u64,
			"encode_anim"
		);
		let warning = err.map(|e| format!("WebPAnimEncodeError:{:?}", e));
		Ok(Encoded::new(buf, "image/webp", ".webp", warning))
	}

	fn encode_single(&mut self, icc: Option<Vec<u8>>) -> Output {
		// ICC プロファイルが CMYK の JPEG は、image crate（zune-jpeg）が CMYK 生データを
		// 返さないため専用経路でデコード・変換する。
		if let (Ok(image::ImageFormat::Jpeg), Some(profile)) = (&self.codec, icc.as_deref()) {
			if crate::color::is_cmyk_profile(profile) {
				let src = self.src;
				let cfg = self.cfg;
				let img = timed(&mut self.stats.decode, || {
					decode_cmyk_jpeg(src, profile, cfg)
				})?;
				return self.response_img(img, None);
			}
		}
		let src = self.src;
		let codec = &self.codec;
		let max_decode_pixels = self.cfg.max_decode_pixels;
		let img = timed(&mut self.stats.decode, || {
			let max_alloc = max_decode_pixels.saturating_mul(4);
			match codec {
				Ok(codec) => {
					let mut reader = image::ImageReader::with_format(Cursor::new(src), *codec);
					let mut limits = image::Limits::default();
					limits.max_alloc = Some(max_alloc);
					reader.limits(limits);
					match reader.decode() {
						Ok(image) => Ok(Ok(image)),
						Err(error) if *codec == image::ImageFormat::Ico => Ok(
							decode_embedded_ico_png(src, max_decode_pixels, max_alloc).map_err(
								|fallback_error| {
									format!("{error:?}; IcoPngFallback_{fallback_error}")
								},
							),
						),
						Err(error) => Ok(Err(format!("{error:?}"))),
					}
				}
				Err(Some(e)) => Ok(Err(format!("{:?}", e))),
				_ => Err(ProcessError::coded(
					ProcessErrorKind::Unsupported,
					"Unknown Format",
					"Unknown Format",
				)),
			}
		})?;
		match img {
			Ok(img) => self.response_img(img, icc),
			Err(e) => Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				format!("DecodeError_{}", e),
				"DecodeError",
			)),
		}
	}

	pub(crate) fn response_img(&mut self, img: DynamicImage, icc: Option<Vec<u8>>) -> Output {
		let start = Instant::now();
		let result = self.response_img_inner(img, icc);
		self.stats.encode += start.elapsed();
		result
	}

	fn response_img_inner(&mut self, img: DynamicImage, icc: Option<Vec<u8>>) -> Output {
		let img = match self.codec {
			Ok(image::ImageFormat::Jpeg) | Ok(image::ImageFormat::Tiff) => {
				exif_rotate(self.src, img)
			}
			_ => img,
		};
		// 非可逆出力では ICC プロファイルの色空間から sRGB へ変換する。
		// 可逆出力ではピクセルを変更せず、プロファイルを出力側へ転送する。
		let img = if !self.opts.lossless {
			match icc.as_deref() {
				Some(profile) => {
					crate::color::convert_to_srgb(img, profile).unwrap_or_else(|img| img)
				}
				None => img,
			}
		} else {
			img
		};
		// lossless 指定時、WebP 可逆圧縮でネイティブに表現できない入力
		// (16bit 画像など) は PNG で出力し、ビット深度を維持する。
		if self.opts.lossless && !self.opts.badge && !is_webp_lossless_compatible(&img) {
			let img = resize_lossless(img, self.opts, self.cfg).ok_or_else(resize_error)?;
			let mut buf = vec![];
			let mut encoder = image::codecs::png::PngEncoder::new(&mut buf);
			if let Some(profile) = icc.as_deref() {
				encoder.set_icc_profile(profile.to_vec()).map_err(|e| {
					ProcessError::new(ProcessErrorKind::Encode, format!("png icc {:?}", e))
				})?;
			}
			return match img.write_with_encoder(encoder) {
				Ok(_) => Ok(Encoded::new(buf, "image/png", ".png", None)),
				Err(e) => Err(encode_error(e)),
			};
		}
		let img = resize(img, self.opts, self.cfg).ok_or_else(resize_error)?;
		if self.opts.badge && badge_entropy(&img.to_luma8()) < 0.1 {
			return Err(ProcessError::coded(
				ProcessErrorKind::BadgeSkipped,
				"badge entropy too low",
				"BadgeSkipped",
			));
		}
		let mut buf = vec![];
		let (format, content_type, ext) = if self.opts.badge {
			(image::ImageFormat::Png, "image/png", ".png")
		} else if self.opts.accept_avif && self.cfg.encode_avif && !self.opts.lossless {
			(image::ImageFormat::Avif, "image/avif", ".avif")
		} else {
			let rgba = img.into_rgba8();
			let has_transparency = rgba.pixels().any(|p| p.0[3] < 255);
			// lossless 指定時は透過の有無によらず可逆 WebP で出力する (JPEG は非可逆のため)。
			if has_transparency || self.opts.lossless {
				let width = rgba.width();
				let height = rgba.height();
				let encoder = webp::Encoder::from_rgba(rgba.as_raw(), width, height);
				let config = webp_config(self.opts, self.cfg);
				let mem = encoder.encode_advanced(&config).map_err(encode_error)?;
				buf.extend_from_slice(&mem);
				if self.opts.lossless {
					if let Some(profile) = icc.as_deref() {
						buf = crate::color::embed_webp_icc(&buf, profile).ok_or_else(|| {
							ProcessError::new(
								ProcessErrorKind::Unsupported,
								"Cannot preserve ICC profile in RGB WebP output",
							)
						})?;
					}
				}
				return Ok(Encoded::new(buf, "image/webp", ".webp", None));
			} else {
				let quality = self.opts.jpeg_quality.unwrap_or(self.cfg.jpeg_quality);
				return match turbojpeg::compress_image(&rgba, quality, turbojpeg::Subsamp::Sub2x2) {
					Ok(mem) => {
						buf.extend_from_slice(&mem);
						Ok(Encoded::new(buf, "image/jpeg", ".jpeg", None))
					}
					Err(e) => Err(encode_error(e)),
				};
			}
		};
		match img.write_to(&mut Cursor::new(&mut buf), format) {
			Ok(_) => Ok(Encoded::new(buf, content_type, ext, None)),
			Err(e) => Err(encode_error(e)),
		}
	}
}

/// JPEG の APP14 マーカーから Adobe transform 値を取得する。
/// APP14 がなければ None、SOS/EOI に達するか壊れている場合も None を返す。
fn cmyk_jpeg_adobe_transform(src: &[u8]) -> Option<u8> {
	if !src.starts_with(&[0xff, 0xd8]) {
		return None;
	}
	let mut off = 2usize;
	loop {
		if *src.get(off)? != 0xff {
			return None;
		}
		while *src.get(off)? == 0xff {
			off += 1;
		}
		let marker = *src.get(off)?;
		off += 1;
		match marker {
			0xda | 0xd9 => return None,
			0x01 | 0xd0..=0xd8 => continue,
			0x00 => return None,
			_ => {}
		}
		let len = u16::from_be_bytes([*src.get(off)?, *src.get(off + 1)?]) as usize;
		if len < 2 {
			return None;
		}
		let end = off.checked_add(len)?;
		let data = src.get(off + 2..end)?;
		if marker == 0xee && data.len() >= 12 && data.starts_with(b"Adobe") {
			return Some(data[11]);
		}
		off = end;
	}
}

/// CMYK ICC プロファイル付き JPEG をデコードし、sRGB の RgbImage に変換する。
fn decode_cmyk_jpeg(
	src: &[u8],
	icc: &[u8],
	cfg: &ProcessorConfig,
) -> Result<DynamicImage, ProcessError> {
	let input = lcms2::Profile::new_icc(icc).map_err(|e| {
		ProcessError::new(
			ProcessErrorKind::Decode,
			format!("JPEG ICC profile: {:?}", e),
		)
	})?;
	if input.color_space() != lcms2::ColorSpaceSignature::CmykData {
		return Err(ProcessError::new(
			ProcessErrorKind::Decode,
			"JPEG ICC profile is not CMYK",
		));
	}

	let adobe = cmyk_jpeg_adobe_transform(src);
	// YCCK (=2) は CMYK の符号化形式であり、CMYK ICC と併用できる。
	// jpeg-decoder が CMYK に戻すため、そのまま後続の色変換に渡す。
	if matches!(adobe, Some(1)) {
		return Err(ProcessError::new(
			ProcessErrorKind::Decode,
			"Unsupported Adobe color transform for CMYK ICC JPEG",
		));
	}

	let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(src));
	decoder.read_info().map_err(|e| {
		ProcessError::new(
			ProcessErrorKind::Decode,
			format!("CMYK JPEG header: {:?}", e),
		)
	})?;
	let info = decoder
		.info()
		.ok_or_else(|| ProcessError::new(ProcessErrorKind::Decode, "Missing CMYK JPEG metadata"))?;
	if info.pixel_format != jpeg_decoder::PixelFormat::CMYK32 {
		return Err(ProcessError::new(
			ProcessErrorKind::Decode,
			"CMYK ICC attached to a non-CMYK JPEG",
		));
	}

	let (width, height) = (u32::from(info.width), u32::from(info.height));
	if !dimensions_allowed_for(cfg.max_decode_pixels, width as u64, height as u64) {
		return Err(ProcessError::new(
			ProcessErrorKind::DecodeLimit,
			format!("DecodeDimensions {}x{} over limit", width, height),
		));
	}

	let pixels = (width as usize)
		.checked_mul(height as usize)
		.ok_or_else(|| {
			ProcessError::new(ProcessErrorKind::DecodeLimit, "CMYK JPEG size overflow")
		})?;
	let expected = pixels.checked_mul(4).ok_or_else(|| {
		ProcessError::new(ProcessErrorKind::DecodeLimit, "CMYK JPEG size overflow")
	})?;
	decoder.set_max_decoding_buffer_size(expected);

	// jpeg-decoder 0.3.2 は CMYK を反転し、YCCK は K を反転して返す。
	let mut cmyk = decoder.decode().map_err(|e| {
		ProcessError::new(
			ProcessErrorKind::Decode,
			format!("CMYK JPEG decode: {:?}", e),
		)
	})?;
	if cmyk.len() != expected {
		return Err(ProcessError::new(
			ProcessErrorKind::Decode,
			"Invalid CMYK buffer size",
		));
	}
	// Adobe CMYK / YCCK では上のデコーダ出力をそのまま使う。
	// APP14 のない通常 CMYK では、デコーダによる反転を戻す。
	if adobe.is_none() {
		for value in &mut cmyk {
			*value = 255 - *value;
		}
	}

	let srgb = lcms2::Profile::new_srgb();
	let transform: lcms2::Transform<[u8; 4], [u8; 3]> = lcms2::Transform::new(
		&input,
		lcms2::PixelFormat::CMYK_8,
		&srgb,
		lcms2::PixelFormat::RGB_8,
		lcms2::Intent::Perceptual,
	)
	.map_err(|e| {
		ProcessError::new(
			ProcessErrorKind::Decode,
			format!("CMYK ICC transform: {:?}", e),
		)
	})?;

	let mut rgb = image::RgbImage::new(width, height);
	let mut row_in = vec![[0u8; 4]; width as usize];
	let mut row_out = vec![[0u8; 3]; width as usize];
	for (y, row) in cmyk.chunks_exact(width as usize * 4).enumerate() {
		for (pixel, bytes) in row_in.iter_mut().zip(row.chunks_exact(4)) {
			pixel.copy_from_slice(bytes);
		}
		transform.transform_pixels(&row_in, &mut row_out);
		for (x, pixel) in row_out.iter().enumerate() {
			rgb.put_pixel(x as u32, y as u32, image::Rgb(*pixel));
		}
	}

	Ok(DynamicImage::ImageRgb8(rgb))
}

/// badge の輝度ヒストグラムのエントロピー。ほぼ単色の画像は値が小さくなる。
fn badge_entropy(img: &image::GrayImage) -> f32 {
	let mut hist = [0u64; 256];
	for p in img.pixels() {
		hist[p.0[0] as usize] += 1;
	}
	let total = (img.width() as f32) * (img.height() as f32);
	if total <= 0.0 {
		return 0.0;
	}
	let mut entropy = 0.0f32;
	for &count in &hist {
		if count == 0 {
			continue;
		}
		let p = count as f32 / total;
		entropy -= p * p.log2();
	}
	entropy
}

fn encode_error(e: impl std::fmt::Debug) -> ProcessError {
	ProcessError::coded(
		ProcessErrorKind::Encode,
		format!("EncodeError_{:?}", e),
		"EncodeError",
	)
}

fn jpegxr_img(
	width: u32,
	height: u32,
	stride: usize,
	buffer: Vec<u8>,
	info: jpegxr::PixelFormat,
) -> Option<DynamicImage> {
	match info {
		jpegxr::PixelFormat::PixelFormat8bppGray => {
			image::ImageBuffer::from_raw(width, height, buffer).map(DynamicImage::ImageLuma8)
		}
		jpegxr::PixelFormat::PixelFormat24bppBGR => {
			let mut buffer = buffer;
			for y in 0..height {
				for x in 0..width {
					let offset = y as usize * stride + x as usize * 3;
					buffer.swap(offset, offset + 2);
				}
			}
			image::ImageBuffer::from_raw(width, height, buffer).map(DynamicImage::ImageRgb8)
		}
		jpegxr::PixelFormat::PixelFormat24bppRGB => {
			image::ImageBuffer::from_raw(width, height, buffer).map(DynamicImage::ImageRgb8)
		}
		jpegxr::PixelFormat::PixelFormat32bppBGR => {
			let mut raw_img = Vec::with_capacity(width as usize * height as usize * 3);
			for y in 0..height {
				for x in 0..width {
					let offset = y as usize * stride + x as usize * 4;
					raw_img.push(buffer[offset + 2]);
					raw_img.push(buffer[offset + 1]);
					raw_img.push(buffer[offset]);
				}
			}
			image::ImageBuffer::from_raw(width, height, raw_img).map(DynamicImage::ImageRgb8)
		}
		jpegxr::PixelFormat::PixelFormat32bppBGRA => {
			let mut buffer = buffer;
			for y in 0..height {
				for x in 0..width {
					let offset = y as usize * stride + x as usize * 4;
					buffer.swap(offset, offset + 2);
				}
			}
			image::ImageBuffer::from_raw(width, height, buffer).map(DynamicImage::ImageRgba8)
		}
		jpegxr::PixelFormat::PixelFormat32bppRGB => {
			let mut raw_img = Vec::with_capacity(height as usize * 3);
			for y in 0..height {
				for x in 0..width {
					let offset = y as usize * stride + x as usize * 4;
					raw_img.push(buffer[offset]);
					raw_img.push(buffer[offset + 1]);
					raw_img.push(buffer[offset + 2]);
				}
			}
			image::ImageBuffer::from_raw(width, height, raw_img).map(DynamicImage::ImageRgb8)
		}
		jpegxr::PixelFormat::PixelFormat32bppRGBA => {
			image::ImageBuffer::from_raw(width, height, buffer).map(DynamicImage::ImageRgba8)
		}
		_ => None,
	}
}

/// webpクレートは終端タイムスタンプを渡せず最終フレームが平均尺になるため、総尺から逆算して書き換える。
fn set_last_anmf_duration(buf: &mut [u8], total_ms: u32) {
	if buf.len() < 12 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" {
		return;
	}
	let read24 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], 0]);
	let mut pos = 12;
	let mut last: Option<usize> = None;
	let mut sum_before_last: u32 = 0;
	while pos + 8 <= buf.len() {
		let size = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap()) as usize;
		let payload = pos + 8;
		if &buf[pos..pos + 4] == b"ANMF" && payload + 16 <= buf.len() {
			if let Some(prev) = last {
				sum_before_last = sum_before_last.saturating_add(read24(&buf[prev..prev + 3]));
			}
			last = Some(payload + 12);
		}
		pos = payload.saturating_add(size).saturating_add(size & 1);
	}
	if let Some(off) = last {
		if total_ms >= sum_before_last {
			let d = (total_ms - sum_before_last).min(0xFF_FFFF);
			buf[off..off + 3].copy_from_slice(&d.to_le_bytes()[..3]);
		}
	}
}
pub fn image_to_frame(
	image: &'_ DynamicImage,
	timestamp: i32,
) -> Result<webp::AnimFrame<'_>, &'static str> {
	match image {
		DynamicImage::ImageLuma8(_) => Err("Unimplemented"),
		DynamicImage::ImageLumaA8(_) => Err("Unimplemented"),
		DynamicImage::ImageRgb8(image) => Ok(webp::AnimFrame::from_rgb(
			image.as_ref(),
			image.width(),
			image.height(),
			timestamp,
		)),
		DynamicImage::ImageRgba8(image) => Ok(webp::AnimFrame::from_rgba(
			image.as_ref(),
			image.width(),
			image.height(),
			timestamp,
		)),
		_ => Err("Unimplemented"),
	}
}

fn jxl_render_to_image(render: &jxl_oxide::Render) -> Option<DynamicImage> {
	let mut stream = render.stream();
	let width = stream.width();
	let height = stream.height();
	let channels = stream.channels() as usize;
	let len = (width as usize)
		.checked_mul(height as usize)?
		.checked_mul(channels)?;
	let mut buf = vec![0u8; len];
	stream.write_to_buffer(&mut buf);
	match channels {
		1 => image::ImageBuffer::from_raw(width, height, buf).map(DynamicImage::ImageLuma8),
		2 => image::ImageBuffer::from_raw(width, height, buf).map(DynamicImage::ImageLumaA8),
		3 => image::ImageBuffer::from_raw(width, height, buf).map(DynamicImage::ImageRgb8),
		4 => image::ImageBuffer::from_raw(width, height, buf).map(DynamicImage::ImageRgba8),
		_ => None,
	}
}

fn resize_inner(
	img: DynamicImage,
	max_width: u32,
	max_height: u32,
	filter: fast_image_resize::FilterType,
) -> Option<DynamicImage> {
	let scale = f32::min(
		max_width as f32 / img.width() as f32,
		max_height as f32 / img.height() as f32,
	);
	let dst_width = 1.max((img.width() as f32 * scale).round() as u32);
	let dst_height = 1.max((img.height() as f32 * scale).round() as u32);
	let src_image = fast_image_resize::images::Image::from_vec_u8(
		img.width(),
		img.height(),
		img.into_rgba8().into_raw(),
		fast_image_resize::PixelType::U8x4,
	);
	let src_image = src_image.ok()?;
	let mut dst_image =
		fast_image_resize::images::Image::new(dst_width, dst_height, src_image.pixel_type());
	let mut resizer = fast_image_resize::Resizer::new();
	let options = fast_image_resize::ResizeOptions {
		algorithm: fast_image_resize::ResizeAlg::Convolution(filter),
		..Default::default()
	};
	if resizer
		.resize(&src_image, &mut dst_image, &options)
		.is_err()
	{
		return None;
	}
	let rgba =
		image::RgbaImage::from_raw(dst_image.width(), dst_image.height(), dst_image.into_vec());
	Some(DynamicImage::ImageRgba8(rgba?))
}

#[cfg(test)]
mod tests {
	use super::*;
	fn png_chunk(ctype: &[u8; 4], data: &[u8]) -> Vec<u8> {
		let mut v = Vec::new();
		v.extend_from_slice(&(data.len() as u32).to_be_bytes());
		v.extend_from_slice(ctype);
		v.extend_from_slice(data);
		v.extend_from_slice(&[0, 0, 0, 0]); //CRCはpng_apng_within_budgetで検証されない
		v
	}
	fn build_apng(width: u32, height: u32, frames: u32) -> Vec<u8> {
		let mut v = vec![137, 80, 78, 71, 13, 10, 26, 10];
		let mut ihdr = Vec::new();
		ihdr.extend_from_slice(&width.to_be_bytes());
		ihdr.extend_from_slice(&height.to_be_bytes());
		ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
		v.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
		let mut actl = Vec::new();
		actl.extend_from_slice(&frames.to_be_bytes());
		actl.extend_from_slice(&0u32.to_be_bytes());
		v.extend_from_slice(&png_chunk(b"acTL", &actl));
		v
	}
	fn build_png_without_actl(width: u32, height: u32) -> Vec<u8> {
		let mut v = vec![137, 80, 78, 71, 13, 10, 26, 10];
		let mut ihdr = Vec::new();
		ihdr.extend_from_slice(&width.to_be_bytes());
		ihdr.extend_from_slice(&height.to_be_bytes());
		ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
		v.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
		v.extend_from_slice(&png_chunk(b"IDAT", &[0, 1, 2, 3]));
		v
	}
	fn build_ico_with_grayscale_png() -> Vec<u8> {
		let mut png = Vec::new();
		{
			let mut encoder = png::Encoder::new(&mut png, 2, 2);
			encoder.set_color(png::ColorType::Grayscale);
			encoder.set_depth(png::BitDepth::Eight);
			let mut writer = encoder.write_header().unwrap();
			writer.write_image_data(&[0, 85, 170, 255]).unwrap();
		}
		let mut ico = vec![0, 0, 1, 0, 1, 0, 2, 2, 0, 0, 1, 0, 8, 0];
		ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
		ico.extend_from_slice(&22u32.to_le_bytes());
		ico.extend_from_slice(&png);
		ico
	}

	fn anmf_durations(buf: &[u8]) -> Vec<u32> {
		let mut v = vec![];
		let mut pos = 12;
		while pos + 8 <= buf.len() {
			let size = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap()) as usize;
			if &buf[pos..pos + 4] == b"ANMF" {
				let d = pos + 8 + 12;
				v.push(u32::from_le_bytes([buf[d], buf[d + 1], buf[d + 2], 0]));
			}
			pos += 8 + size + (size & 1);
		}
		v
	}
	#[test]
	fn anim_webp_keeps_per_frame_durations() {
		let conf = webp::WebPConfig::new().unwrap();
		let colors = [[255u8, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
		let imgs: Vec<DynamicImage> = colors
			.iter()
			.map(|c| DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 4, image::Rgba(*c))))
			.collect();
		let delays: [u32; 3] = [100, 800, 700];
		let mut enc = webp::AnimEncoder::new(4, 4, &conf);
		let mut ts = 0;
		for (img, d) in imgs.iter().zip(delays) {
			enc.add_frame(image_to_frame(img, ts as i32).unwrap())
				.unwrap();
			ts += d;
		}
		let mut buf = enc.encode();
		set_last_anmf_duration(&mut buf, ts);
		assert_eq!(anmf_durations(&buf), delays);
	}
	#[test]
	fn ico_with_non_rgba_png_uses_embedded_png_fallback() {
		let ico = build_ico_with_grayscale_png();
		let standard_decode =
			image::ImageReader::with_format(std::io::Cursor::new(&ico), image::ImageFormat::Ico)
				.decode();
		assert!(standard_decode.is_err());

		let decoded = decode_embedded_ico_png(&ico, 4, 16).unwrap();
		assert_eq!(decoded.dimensions(), (2, 2));
	}
	fn build_16bit_apng(separate_default_image: bool) -> Vec<u8> {
		let mut data = Vec::new();
		{
			let mut encoder = png::Encoder::new(&mut data, 2, 1);
			encoder.set_color(png::ColorType::Rgba);
			encoder.set_depth(png::BitDepth::Sixteen);
			encoder.set_animated(2, 3).unwrap();
			encoder.set_sep_def_img(separate_default_image).unwrap();
			let mut writer = encoder.write_header().unwrap();
			writer
				.write_image_data(&[
					0xff, 0xff, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff,
				])
				.unwrap();
			if separate_default_image {
				writer
					.write_image_data(&[
						0xff, 0xff, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff,
					])
					.unwrap();
			}
			writer.set_frame_dimension(1, 1).unwrap();
			writer.set_frame_position(1, 0).unwrap();
			writer.set_frame_delay(1, 10).unwrap();
			writer.set_blend_op(png::BlendOp::Over).unwrap();
			writer.set_dispose_op(png::DisposeOp::Background).unwrap();
			writer
				.write_image_data(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff])
				.unwrap();
			writer.finish().unwrap();
		}
		data
	}

	#[test]
	fn apng_non_png_data_is_ok() {
		assert!(png_apng_within_budget(b"not a png at all", 1_000_000).is_ok());
	}
	#[test]
	fn normalizes_16bit_apng_for_image_decoder() {
		let normalized = normalize_16bit_apng(&build_16bit_apng(false)).unwrap();
		assert_eq!(png_bit_depth(&normalized), Some(8));
		let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(normalized))
			.unwrap()
			.apng()
			.unwrap();
		let frames = decoder.into_frames().collect_frames().unwrap();
		assert_eq!(frames.len(), 2);
		assert_eq!(frames[0].buffer().dimensions(), (2, 1));
		assert_eq!(frames[1].buffer().dimensions(), (2, 1));
	}
	#[test]
	fn normalizes_16bit_apng_with_separate_default_image() {
		let normalized = normalize_16bit_apng(&build_16bit_apng(true)).unwrap();
		let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(normalized))
			.unwrap()
			.apng()
			.unwrap();
		assert_eq!(decoder.into_frames().collect_frames().unwrap().len(), 2);
	}
	#[test]
	fn apng_within_budget_is_ok() {
		let data = build_apng(10, 10, 5);
		assert!(png_apng_within_budget(&data, 10_000).is_ok());
	}
	#[test]
	fn apng_frames_at_limit_is_ok() {
		// ちょうどANIMATION_FRAMES_LIMITフレームは許可される(オフバイワン境界)。
		let data = build_apng(1, 1, ANIMATION_FRAMES_LIMIT as u32);
		assert!(png_apng_within_budget(&data, ANIMATION_FRAMES_LIMIT).is_ok());
	}
	#[test]
	fn apng_frames_over_limit_is_err() {
		let data = build_apng(1, 1, ANIMATION_FRAMES_LIMIT as u32 + 1);
		let err = png_apng_within_budget(&data, ANIMATION_FRAMES_LIMIT + 1).unwrap_err();
		assert!(err.contains("FramesLimit"), "{}", err);
	}
	#[test]
	fn apng_decode_pixels_over_budget_is_err() {
		let data = build_apng(100_000, 100_000, 2);
		let err = png_apng_within_budget(&data, 1_000).unwrap_err();
		assert!(err.contains("DecodePixels"), "{}", err);
	}
	#[test]
	fn png_without_actl_is_ok() {
		// acTLの無い通常PNGはIDATで走査を止め、通常のPNGデコード経路に任せる。
		let data = build_png_without_actl(10, 10);
		assert!(png_apng_within_budget(&data, 1_000_000).is_ok());
	}
	#[test]
	fn apng_truncated_chunk_is_ok() {
		// 長さが宣言長より短い壊れたチャンクではpanicせず、走査を止めて
		// 通常のデコード経路にfail-openする。
		let mut data = vec![137, 80, 78, 71, 13, 10, 26, 10];
		data.extend_from_slice(&[0, 0, 0, 20]);
		data.extend_from_slice(b"IHDR");
		assert!(png_apng_within_budget(&data, 1_000_000).is_ok());
	}

	fn gif_frame(width: u16, height: u16) -> Vec<u8> {
		let mut v = vec![0x2C];
		v.extend_from_slice(&0u16.to_le_bytes()); //left
		v.extend_from_slice(&0u16.to_le_bytes()); //top
		v.extend_from_slice(&width.to_le_bytes());
		v.extend_from_slice(&height.to_le_bytes());
		v.push(0); //packed:LCT無し
		v.push(2); //LZW最小コードサイズ
		v.push(1); //サブブロック長
		v.push(0); //画像データ1バイト
		v.push(0); //ゼロ長ブロックで終端
		v
	}
	fn gif_ext() -> Vec<u8> {
		vec![0x21, 0xF9, 4, 0, 0, 0, 0, 0]
	}
	fn build_gif(canvas_w: u16, canvas_h: u16, frames: &[Vec<u8>]) -> Vec<u8> {
		let mut v = Vec::new();
		v.extend_from_slice(b"GIF89a");
		v.extend_from_slice(&canvas_w.to_le_bytes());
		v.extend_from_slice(&canvas_h.to_le_bytes());
		v.push(0); //packed:GCT無し
		v.push(0); //背景色インデックス
		v.push(0); //画素比
		for f in frames {
			v.extend_from_slice(f);
		}
		v.push(0x3B); //トレーラー
		v
	}

	#[test]
	fn gif_non_gif_data_is_ok() {
		assert!(gif_animation_within_budget(b"not a gif", 1_000_000).is_ok());
	}
	#[test]
	fn gif_single_frame_is_ok() {
		let data = build_gif(10, 10, &[gif_frame(10, 10)]);
		assert!(gif_animation_within_budget(&data, 1_000).is_ok());
	}
	#[test]
	fn gif_frames_at_limit_is_ok() {
		let frames: Vec<Vec<u8>> = (0..ANIMATION_FRAMES_LIMIT)
			.map(|_| gif_frame(1, 1))
			.collect();
		let data = build_gif(1, 1, &frames);
		assert!(gif_animation_within_budget(&data, ANIMATION_FRAMES_LIMIT).is_ok());
	}
	#[test]
	fn gif_frames_over_limit_is_err() {
		let frames: Vec<Vec<u8>> = (0..ANIMATION_FRAMES_LIMIT + 1)
			.map(|_| gif_frame(1, 1))
			.collect();
		let data = build_gif(1, 1, &frames);
		let err = gif_animation_within_budget(&data, ANIMATION_FRAMES_LIMIT + 1).unwrap_err();
		assert!(err.contains("FramesLimit"), "{}", err);
	}
	#[test]
	fn gif_decode_pixels_over_budget_is_err() {
		// 修正後の予算は「矩形面積の総和」(G-01)。矩形は論理画面内に収まるが
		// 総和が予算を超えるケースで DecodePixels となる。
		let data = build_gif(100, 100, &[gif_frame(100, 100)]);
		let err = gif_animation_within_budget(&data, 1_000).unwrap_err();
		assert!(err.contains("DecodePixels"), "{}", err);
	}
	#[test]
	fn gif_frame_rect_exceeding_screen_is_err() {
		// G-01 の実 PoC: 論理画面 1x1 に対して矩形 65535x65535 は画面外。
		// 旧予算 (canvas*frames = 1*1*1 = 1) はこれを迂回していたため、矩形が
		// 論理画面を超える場合は FrameRect として事前拒否する。
		let data = build_gif(1, 1, &[gif_frame(65535, 65535)]);
		let err = gif_animation_within_budget(&data, 1_000).unwrap_err();
		assert!(err.contains("FrameRect"), "{}", err);
	}
	#[test]
	fn gif_extension_blocks_are_not_counted_as_frames() {
		// 拡張ブロックをANIMATION_FRAMES_LIMITを超える数だけ挟んでも、実フレームは
		// 1枚だけなのでフレーム数予算には影響しない。
		let mut frames: Vec<Vec<u8>> = (0..ANIMATION_FRAMES_LIMIT + 1).map(|_| gif_ext()).collect();
		frames.push(gif_frame(10, 10));
		let data = build_gif(10, 10, &frames);
		assert!(gif_animation_within_budget(&data, 1_000).is_ok());
	}

	fn test_config(max_size: u64) -> (ProcessorConfig, ProcessOptions) {
		let cfg = ProcessorConfig {
			max_decode_pixels: (max_size / 4).max(1),
			load_system_fonts: false,
			..Default::default()
		};
		(cfg, ProcessOptions::default())
	}

	fn make_frame() -> Result<image::Frame, image::ImageError> {
		let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
		Ok(image::Frame::from_parts(
			img,
			0,
			0,
			image::Delay::from_saturating_duration(std::time::Duration::from_millis(10)),
		))
	}

	#[test]
	fn encode_anim_allows_exactly_frame_limit() {
		// オフバイワン修正の回帰テスト:ちょうどANIMATION_FRAMES_LIMIT枚は成功する
		// (修正前は`allow_frames`が1000枚目で0になり誤ってFramesLimitエラーになっていた)。
		let frames: Vec<_> = (0..ANIMATION_FRAMES_LIMIT).map(|_| make_frame()).collect();
		let frames = image::Frames::new(Box::new(frames.into_iter()));
		let (cfg, opts) = test_config(1_000_000);
		let mut job = Job::new(&[], &opts, &cfg, Err(None));
		assert!(job.encode_anim(frames, 0, None).is_ok());
	}
	#[test]
	fn encode_anim_rejects_over_frame_limit() {
		let frames: Vec<_> = (0..ANIMATION_FRAMES_LIMIT + 1)
			.map(|_| make_frame())
			.collect();
		let frames = image::Frames::new(Box::new(frames.into_iter()));
		let (cfg, opts) = test_config(1_000_000);
		let mut job = Job::new(&[], &opts, &cfg, Err(None));
		let err = job.encode_anim(frames, 0, None).unwrap_err();
		assert_eq!(err.kind, ProcessErrorKind::DecodeLimit);
		assert!(
			err.message
				.contains(format!("FramesLimit {}", ANIMATION_FRAMES_LIMIT).as_str()),
			"{}",
			err.message
		);
	}

	/// 指定した表示時間(ms)のフレーム列を`encode_anim`に通し、出力WebPの各ANMF durationを返す。
	/// 隣接フレームが同一だとlibwebpに統合されるため、フレームごとに色を変える。
	fn encode_anim_durations(delays: &[u32]) -> Vec<u32> {
		let frames: Vec<_> = delays
			.iter()
			.enumerate()
			.map(|(i, &d)| {
				let c = (i as u8).wrapping_mul(80);
				let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([c, 255 - c, 0, 255]));
				Ok(image::Frame::from_parts(
					img,
					0,
					0,
					image::Delay::from_saturating_duration(std::time::Duration::from_millis(
						d as u64,
					)),
				))
			})
			.collect();
		let frames = image::Frames::new(Box::new(frames.into_iter()));
		let (cfg, opts) = test_config(1_000_000);
		let mut job = Job::new(&[], &opts, &cfg, Err(None));
		let encoded = job.encode_anim(frames, 0, None).unwrap();
		anmf_durations(&encoded.bytes)
	}
	#[test]
	fn encode_anim_keeps_per_frame_durations() {
		// 開始時刻と終了時刻の取り違えなど、encode_anim内のタイムスタンプ計算の回帰を検出する。
		let delays = [100, 800, 700];
		assert_eq!(encode_anim_durations(&delays), delays);
	}
	#[test]
	fn encode_anim_keeps_zero_last_frame_duration() {
		// 最終フレームの表示時間が0msでも平均尺で上書きされずに0msのまま出力される。
		let delays = [100, 800, 0];
		assert_eq!(encode_anim_durations(&delays), delays);
	}

	/// 出力 WebP の ANIM チャンクから loop_count を読む。
	/// payload は背景色4バイト + loop_count(u16 LE) の計6バイト。
	fn webp_anim_loop_count(buf: &[u8]) -> u32 {
		assert_eq!(&buf[0..4], b"RIFF");
		assert_eq!(&buf[8..12], b"WEBP");
		let mut pos = 12;
		while pos + 8 <= buf.len() {
			let size = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap()) as usize;
			if &buf[pos..pos + 4] == b"ANIM" {
				let payload = &buf[pos + 8..pos + 8 + size];
				assert!(payload.len() >= 6, "short ANIM payload");
				return u16::from_le_bytes([payload[4], payload[5]]) as u32;
			}
			pos += 8 + size + (size & 1);
		}
		panic!("ANIM chunk not found");
	}

	/// encode_img で処理する (上流の encode_raster に相当)。
	fn encode_raster(src: &[u8], codec: image::ImageFormat) -> Encoded {
		let (cfg, opts) = test_config(1_000_000);
		let mut job = Job::new(src, &opts, &cfg, Ok(codec));
		job.encode_img().unwrap()
	}

	fn build_apng_with_plays(num_plays: u32) -> Vec<u8> {
		let mut out = Vec::new();
		{
			let mut enc = png::Encoder::new(std::io::Cursor::new(&mut out), 2, 2);
			enc.set_color(png::ColorType::Rgba);
			enc.set_depth(png::BitDepth::Eight);
			enc.set_animated(2, num_plays).unwrap();
			let mut writer = enc.write_header().unwrap();
			writer.set_frame_delay(1, 10).unwrap();
			writer
				.write_image_data(&[255, 0, 0, 255].repeat(4))
				.unwrap();
			writer.set_frame_delay(1, 10).unwrap();
			writer
				.write_image_data(&[0, 255, 0, 255].repeat(4))
				.unwrap();
			writer.finish().unwrap();
		}
		out
	}

	#[test]
	fn apng_finite_loop_count_is_preserved() {
		let src = build_apng_with_plays(3);
		let resp = encode_raster(&src, image::ImageFormat::Png);
		assert_eq!(webp_anim_loop_count(&resp.bytes), 3);
	}

	#[test]
	fn apng_infinite_loop_count_stays_infinite() {
		let src = build_apng_with_plays(0);
		let resp = encode_raster(&src, image::ImageFormat::Png);
		assert_eq!(webp_anim_loop_count(&resp.bytes), 0);
	}

	fn build_gif_with_repeat(repeat: image::codecs::gif::Repeat) -> Vec<u8> {
		let mut out = Vec::new();
		{
			let mut enc = image::codecs::gif::GifEncoder::new(&mut out);
			enc.set_repeat(repeat).unwrap();
			for color in [[255, 0, 0, 255], [0, 255, 0, 255]] {
				let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(color));
				let frame = image::Frame::from_parts(
					img,
					0,
					0,
					image::Delay::from_saturating_duration(Duration::from_millis(10)),
				);
				enc.encode_frame(frame).unwrap();
			}
		}
		out
	}

	#[test]
	fn gif_finite_loop_count_is_preserved() {
		let src = build_gif_with_repeat(image::codecs::gif::Repeat::Finite(3));
		let resp = encode_raster(&src, image::ImageFormat::Gif);
		assert_eq!(webp_anim_loop_count(&resp.bytes), 3);
	}

	#[test]
	fn gif_infinite_loop_count_stays_infinite() {
		let src = build_gif_with_repeat(image::codecs::gif::Repeat::Infinite);
		let resp = encode_raster(&src, image::ImageFormat::Gif);
		assert_eq!(webp_anim_loop_count(&resp.bytes), 0);
	}

	#[test]
	fn apng_loop_count_over_webp_limit_is_clamped() {
		// WebP の loop_count は u16 のため、libwebp が拒否して panic しないこと。
		let src = build_apng_with_plays(u16::MAX as u32 + 1);
		let resp = encode_raster(&src, image::ImageFormat::Png);
		assert_eq!(webp_anim_loop_count(&resp.bytes), u16::MAX as u32);
	}

	fn tiff_with_orientation(img: &image::GrayImage, orientation: u16) -> Vec<u8> {
		let width = img.width();
		let height = img.height();
		let strip_byte_counts = (width * height) as usize;
		let ifd_size = 2 + 10 * 12 + 4;
		let data_offset = 8 + ifd_size;
		let mut out = Vec::new();
		out.extend_from_slice(b"II");
		out.extend_from_slice(&42u16.to_le_bytes());
		out.extend_from_slice(&8u32.to_le_bytes());
		out.extend_from_slice(&10u16.to_le_bytes());
		let entries = [
			(256u16, 3u16, 1u32, width as u32),             // ImageWidth
			(257u16, 3u16, 1u32, height as u32),            // ImageLength
			(258u16, 3u16, 1u32, 8u32),                     // BitsPerSample
			(259u16, 3u16, 1u32, 1u32),                     // Compression
			(262u16, 3u16, 1u32, 1u32),                     // PhotometricInterpretation
			(273u16, 4u16, 1u32, data_offset as u32),       // StripOffsets
			(274u16, 3u16, 1u32, orientation as u32),       // Orientation
			(277u16, 3u16, 1u32, 1u32),                     // SamplesPerPixel
			(278u16, 4u16, 1u32, height as u32),            // RowsPerStrip
			(279u16, 4u16, 1u32, strip_byte_counts as u32), // StripByteCounts
		];
		for (tag, typ, count, value) in entries {
			out.extend_from_slice(&tag.to_le_bytes());
			out.extend_from_slice(&typ.to_le_bytes());
			out.extend_from_slice(&count.to_le_bytes());
			out.extend_from_slice(&value.to_le_bytes());
		}
		out.extend_from_slice(&0u32.to_le_bytes());
		out.extend_from_slice(img.as_raw());
		out
	}

	#[test]
	fn exif_rotate_preserves_gray_pixels() {
		let img = image::GrayImage::from_pixel(8, 8, image::Luma([123]));
		let src = tiff_with_orientation(&img, 6);
		let rotated = exif_rotate(&src, DynamicImage::ImageLuma8(img.clone()));
		assert!(matches!(rotated, DynamicImage::ImageLuma8(_)));
		// Orientation=6 (rotate90) swaps width and height.
		assert_eq!(rotated.dimensions(), (8, 8));
	}
}
