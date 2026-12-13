use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

#[cfg(feature = "avif-decoder")]
mod avif_seq;
#[cfg(feature = "server")]
pub mod browsersafe;
mod color;
mod image_test;
pub(crate) mod img;
mod mng;
mod svg;

/// リサイズに使うフィルター。
#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum FilterType {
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

/// 画像処理の設定。
#[derive(Clone, Debug)]
pub struct ProcessorConfig {
	pub max_pixels: u32,
	pub max_decode_pixels: u64,
	pub filter_type: FilterType,
	pub webp_quality: f32,
	/// WebPエンコードのmethod(0-6)。
	pub webp_method: i32,
	/// 透過の無い画像をJPEGで出力するときの品質(0-100)。
	pub jpeg_quality: i32,
	pub encode_avif: bool,
	pub load_system_fonts: bool,
	/// 追加で読み込むフォントのディレクトリ。存在しないものは読み飛ばす。
	pub font_dirs: Vec<std::path::PathBuf>,
	/// SVG の font-family が見つからないときと、総称フォント名 (sans-serif など)
	/// に使うフォント。None か DB に無い名前なら、埋め込みの Aileron を使う。
	pub default_font_family: Option<String>,
}

impl Default for ProcessorConfig {
	fn default() -> Self {
		Self {
			max_pixels: 2048,
			max_decode_pixels: 32 * 1024 * 1024 / 4,
			filter_type: FilterType::Triangle,
			webp_quality: 75.0,
			webp_method: 4,
			jpeg_quality: 85,
			encode_avif: false,
			load_system_fonts: true,
			font_dirs: Vec::new(),
			default_font_family: None,
		}
	}
}

#[derive(Clone, Debug, Default)]
pub struct ProcessOptions {
	pub emoji: bool,
	pub avatar: bool,
	pub r#static: bool,
	pub preview: bool,
	pub badge: bool,
	/// 入力の`Content-Type`。先頭バイトで判定できない形式(JPEG XL・HEIC・PDFなど)の判定に使う。
	pub content_type_hint: Option<String>,
	/// AVIFで出力してよいか。`ProcessorConfig::encode_avif`も有効なときだけAVIFにする。
	pub accept_avif: bool,
	/// 出力の最大幅。アスペクト比を維持してこの幅に収める。
	/// None ならプリセットまたは `ProcessorConfig::max_pixels` を使う。
	pub width: Option<u32>,
	/// 出力の最大高さ。アスペクト比を維持してこの高さに収める。
	/// None ならプリセットまたは `ProcessorConfig::max_pixels` を使う。
	pub height: Option<u32>,
	/// WebP の品質 (0..=100)。None なら `ProcessorConfig::webp_quality` を使う。
	pub webp_quality: Option<f32>,
	/// JPEG の品質 (0-100)。None なら `ProcessorConfig::jpeg_quality` を使う。
	pub jpeg_quality: Option<i32>,
	/// WebP を可逆圧縮で出力する。品質は圧縮効率の調整に使われる。
	/// 透過の無い画像も JPEG ではなく可逆 WebP で出力する。
	/// WebP 可逆圧縮で表現できない入力 (16bit 画像など) は PNG で出力される。
	pub lossless: bool,
}

/// アニメーションをエンコードしたときの計測値。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnimStats {
	pub frames: u32,
	pub in_bytes: usize,
	pub out_bytes: usize,
}

/// 処理の計測値。失敗したときも、そこまでの値を返す。
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessStats {
	pub decode: Duration,
	pub encode: Duration,
	pub anim: Option<AnimStats>,
}

#[derive(Clone, Debug)]
pub struct Encoded {
	pub bytes: Vec<u8>,
	pub content_type: &'static str,
	pub ext: &'static str,
	/// 一部のフレームを落とすなど、結果が完全ではないときの理由。
	/// Some のときは長期キャッシュさせないこと。
	pub warning: Option<String>,
	pub stats: ProcessStats,
}

impl Encoded {
	pub(crate) fn new(
		bytes: Vec<u8>,
		content_type: &'static str,
		ext: &'static str,
		warning: Option<String>,
	) -> Self {
		Self {
			bytes,
			content_type,
			ext,
			warning,
			stats: ProcessStats::default(),
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessErrorKind {
	Unsupported,
	DecodeLimit,
	Decode,
	Encode,
	/// リサイズの失敗など、入力によらない内部エラー。
	Internal,
	/// badge がほぼ単色で、表示する意味が無い。
	BadgeSkipped,
}

impl ProcessErrorKind {
	pub fn as_str(&self) -> &'static str {
		match self {
			ProcessErrorKind::Unsupported => "Unsupported",
			ProcessErrorKind::DecodeLimit => "DecodeLimit",
			ProcessErrorKind::Decode => "Decode",
			ProcessErrorKind::Encode => "Encode",
			ProcessErrorKind::Internal => "Internal",
			ProcessErrorKind::BadgeSkipped => "BadgeSkipped",
		}
	}
}

#[derive(Debug)]
pub struct ProcessError {
	pub kind: ProcessErrorKind,
	pub message: String,
	/// エラーの短い識別子。`message`をHTTPヘッダーなどに使えないときの代わりに使う。
	pub code: &'static str,
	pub stats: ProcessStats,
}

impl ProcessError {
	pub fn new(kind: ProcessErrorKind, message: impl Into<String>) -> Self {
		Self::coded(kind, message, kind.as_str())
	}

	pub(crate) fn coded(
		kind: ProcessErrorKind,
		message: impl Into<String>,
		code: &'static str,
	) -> Self {
		Self {
			kind,
			message: message.into(),
			code,
			stats: ProcessStats::default(),
		}
	}
}

impl std::fmt::Display for ProcessError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}: {}", self.kind.as_str(), self.message)
	}
}

impl std::error::Error for ProcessError {}

/// MNG・JNGの先頭バイトか。
pub fn is_mng_or_jng(head: &[u8]) -> bool {
	mng::is_mng_or_jng(head)
}

/// AVIFシーケンス(avis)の先頭バイトか。
#[cfg(feature = "avif-decoder")]
pub fn is_avif_sequence(head: &[u8]) -> bool {
	avif_seq::is_avif_sequence(head)
}

/// 縮小後の最大サイズ(幅, 高さ)。
pub fn image_size_hint(opts: &ProcessOptions, cfg: &ProcessorConfig) -> (u32, u32) {
	img::image_size_hint(opts, cfg)
}

fn is_svg(src: &[u8], content_type_hint: Option<&str>) -> bool {
	if content_type_hint
		.and_then(|s| s.split(';').next())
		.is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("image/svg+xml"))
	{
		return true;
	}
	//utf8にパースできて空白文字を削除した後の先頭部分が<svgの場合はsvg
	std::str::from_utf8(src)
		.map(|s| s.trim().starts_with("<svg"))
		.unwrap_or(false)
}

pub(crate) struct Fonts {
	pub(crate) db: Arc<resvg::usvg::fontdb::Database>,
	pub(crate) default_family: String,
}

pub struct Processor {
	cfg: ProcessorConfig,
	fonts: OnceLock<Fonts>,
}

impl Processor {
	/// フォントはここでは読み込まない。最初に SVG を処理するとき
	/// (= blocking スレッドの上) で読み込む。
	pub fn new(cfg: ProcessorConfig) -> Self {
		Self {
			cfg,
			fonts: OnceLock::new(),
		}
	}

	/// 呼び出し側で作ったフォント DB を使う。総称フォント名の割り当ては呼び出し側で済ませておくこと。
	pub fn with_fontdb(cfg: ProcessorConfig, fontdb: Arc<resvg::usvg::fontdb::Database>) -> Self {
		let default_family = cfg
			.default_font_family
			.clone()
			.filter(|name| {
				fontdb
					.faces()
					.any(|face| face.families.iter().any(|(n, _)| n == name))
			})
			.or_else(|| {
				fontdb
					.faces()
					.find_map(|f| f.families.first().map(|(name, _)| name.clone()))
			})
			.unwrap_or_default();
		let fonts = OnceLock::new();
		let _ = fonts.set(Fonts {
			db: fontdb,
			default_family,
		});
		Self { cfg, fonts }
	}

	pub fn config(&self) -> &ProcessorConfig {
		&self.cfg
	}

	/// フォント DB を今すぐ作る。起動時に済ませて、最初の SVG の処理を遅くしたくない場合に使う。
	/// フォントファイルを読むので、非同期ランタイムからは blocking スレッドで呼ぶこと。
	/// 実際に使われる既定のフォント名を返す。
	pub fn preload_fonts(&self) -> String {
		self.fonts().default_family.clone()
	}

	fn fonts(&self) -> &Fonts {
		self.fonts.get_or_init(|| build_fonts(&self.cfg))
	}

	/// 画像を同期で処理する。デコード・リサイズ・エンコードは CPU バウンドなため、
	/// 非同期ランタイム上で呼び出す場合は `tokio::task::spawn_blocking` などの
	/// ブロッキング用スレッドで実行すること。
	///
	/// # Errors
	/// 形式非対応・デコード/エンコード失敗・デコード上限超過などでエラーを返す。
	pub fn process(&self, src: &[u8], opts: &ProcessOptions) -> Result<Encoded, ProcessError> {
		let hint = opts.content_type_hint.as_deref();
		if is_svg(src, hint) {
			let job = img::Job::new(src, opts, &self.cfg, Err(None));
			return self.encode_svg(job);
		}
		let codec = img::guess_codec(src, hint);
		let mut job = img::Job::new(src, opts, &self.cfg, codec);
		let result = job.encode_img();
		with_stats(result, job.stats)
	}

	fn encode_svg(&self, mut job: img::Job) -> Result<Encoded, ProcessError> {
		let size_hint = img::image_size_hint(job.opts, job.cfg);
		let fonts = self.fonts();
		let start = std::time::Instant::now();
		let rendered = svg::render_svg(
			job.src,
			fonts.db.clone(),
			&fonts.default_family,
			size_hint,
			self.cfg.max_decode_pixels,
		);
		job.stats.decode += start.elapsed();
		let result = match rendered {
			Ok(img) => job.response_img(img, None),
			Err(()) => Err(ProcessError::coded(
				ProcessErrorKind::Decode,
				"SvgEncodeError",
				"SvgEncodeError",
			)),
		};
		with_stats(result, job.stats)
	}
}

fn with_stats(
	result: Result<Encoded, ProcessError>,
	stats: ProcessStats,
) -> Result<Encoded, ProcessError> {
	match result {
		Ok(mut encoded) => {
			encoded.stats = stats;
			Ok(encoded)
		}
		Err(mut error) => {
			error.stats = stats;
			Err(error)
		}
	}
}

fn build_fonts(cfg: &ProcessorConfig) -> Fonts {
	use resvg::usvg::fontdb;
	let mut db = fontdb::Database::new();
	if cfg.load_system_fonts {
		db.load_system_fonts();
	}
	for dir in &cfg.font_dirs {
		if dir.is_dir() {
			db.load_fonts_dir(dir);
		}
	}
	let embedded = db.load_font_source(fontdb::Source::Binary(Arc::new(include_bytes!(
		"../asset/font/Aileron-Light.otf"
	))));
	let embedded_family = embedded
		.first()
		.and_then(|id| db.face(*id))
		.and_then(|face| face.families.first())
		.map(|(name, _)| name.clone())
		.unwrap_or_default();
	// DB の並び順 (= 読み込んだ順) に頼らず、既定のフォントを決める。
	let default_family = cfg
		.default_font_family
		.clone()
		.filter(|name| {
			db.faces()
				.any(|face| face.families.iter().any(|(n, _)| n == name))
		})
		.unwrap_or(embedded_family);
	// fontdb は総称フォント名を Arial / Times New Roman / Courier New に割り当てていて、
	// Linux ではほぼ見つからない。実際に入っているフォントに割り当て直す。
	db.set_sans_serif_family(default_family.clone());
	db.set_serif_family(default_family.clone());
	db.set_monospace_family(default_family.clone());
	Fonts {
		db: Arc::new(db),
		default_family,
	}
}

#[cfg(test)]
mod tests {
	use std::io::Cursor;

	use image::DynamicImage;

	use super::*;

	#[test]
	fn process_dummy_png_avatar() {
		let src = include_bytes!("../asset/dummy.png");
		let processor = Processor::new(ProcessorConfig::default());
		let opts = ProcessOptions {
			avatar: true,
			..Default::default()
		};
		let encoded = processor.process(src, &opts).unwrap();
		assert!(!encoded.bytes.is_empty());
		assert!(encoded.ext == ".webp" || encoded.ext == ".jpeg");
	}

	fn png_bytes(img: image::RgbaImage) -> Vec<u8> {
		let mut src = vec![];
		image::DynamicImage::ImageRgba8(img)
			.write_to(&mut std::io::Cursor::new(&mut src), image::ImageFormat::Png)
			.unwrap();
		src
	}

	/// 透過のある 16x16 のグラデーション画像 (WebP で出力される)。
	fn translucent_rgba() -> image::RgbaImage {
		let mut img = image::RgbaImage::new(16, 16);
		for (x, y, p) in img.enumerate_pixels_mut() {
			*p = image::Rgba([x as u8 * 16, y as u8 * 16, 128, 200]);
		}
		img
	}

	#[test]
	fn process_respects_output_size() {
		let src = include_bytes!("../asset/dummy.png");
		let processor = Processor::new(ProcessorConfig::default());
		let opts = ProcessOptions {
			width: Some(64),
			height: Some(32),
			..Default::default()
		};
		let encoded = processor.process(src, &opts).unwrap();
		let img = image::load_from_memory(&encoded.bytes).unwrap();
		assert_eq!((img.width(), img.height()), (32, 32));
	}

	#[test]
	fn process_respects_webp_quality() {
		// 透過の無い画像は JPEG で出力されるため、透過のある画像で確かめる。
		let src = png_bytes(translucent_rgba());
		let processor = Processor::new(ProcessorConfig::default());
		let low = processor
			.process(
				&src,
				&ProcessOptions {
					webp_quality: Some(1.0),
					..Default::default()
				},
			)
			.unwrap();
		let high = processor
			.process(
				&src,
				&ProcessOptions {
					webp_quality: Some(100.0),
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(low.content_type, "image/webp");
		assert!(high.bytes.len() > low.bytes.len());
	}

	#[test]
	fn process_respects_jpeg_quality() {
		let src = include_bytes!("../asset/dummy.png");
		let processor = Processor::new(ProcessorConfig::default());
		let low = processor
			.process(
				src,
				&ProcessOptions {
					jpeg_quality: Some(1),
					..Default::default()
				},
			)
			.unwrap();
		let high = processor
			.process(
				src,
				&ProcessOptions {
					jpeg_quality: Some(100),
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(low.content_type, "image/jpeg");
		assert!(high.bytes.len() > low.bytes.len());
	}

	#[test]
	fn process_respects_lossless_webp() {
		let img = translucent_rgba();
		let src = png_bytes(img.clone());
		let processor = Processor::new(ProcessorConfig::default());
		let lossy = processor.process(&src, &ProcessOptions::default()).unwrap();
		let lossless = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(lossless.content_type, "image/webp");
		assert_ne!(lossless.bytes, lossy.bytes);
		let decoded =
			image::load_from_memory_with_format(&lossless.bytes, image::ImageFormat::WebP)
				.unwrap()
				.into_rgba8();
		assert_eq!(decoded, img);
	}

	#[test]
	fn process_lossless_opaque_is_webp_not_jpeg() {
		// 透過の無い画像も、lossless 指定時は JPEG ではなく可逆 WebP で出力する。
		let mut img = image::RgbImage::new(16, 16);
		for (x, y, p) in img.enumerate_pixels_mut() {
			*p = image::Rgb([x as u8 * 16, y as u8 * 16, 128]);
		}
		let mut src = vec![];
		image::DynamicImage::ImageRgb8(img.clone())
			.write_to(&mut std::io::Cursor::new(&mut src), image::ImageFormat::Png)
			.unwrap();
		let processor = Processor::new(ProcessorConfig::default());
		let lossy = processor.process(&src, &ProcessOptions::default()).unwrap();
		assert_eq!(lossy.content_type, "image/jpeg");
		let lossless = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(lossless.content_type, "image/webp");
		assert_eq!(lossless.ext, ".webp");
		let decoded =
			image::load_from_memory_with_format(&lossless.bytes, image::ImageFormat::WebP)
				.unwrap()
				.into_rgb8();
		assert_eq!(decoded, img);
	}

	#[test]
	fn process_lossless_ignores_encode_avif() {
		let img = translucent_rgba();
		let src = png_bytes(img.clone());
		let processor = Processor::new(ProcessorConfig {
			encode_avif: true,
			..Default::default()
		});
		let lossy = processor
			.process(
				&src,
				&ProcessOptions {
					accept_avif: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(lossy.content_type, "image/avif");
		let lossless = processor
			.process(
				&src,
				&ProcessOptions {
					accept_avif: true,
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(lossless.content_type, "image/webp");
		let decoded =
			image::load_from_memory_with_format(&lossless.bytes, image::ImageFormat::WebP)
				.unwrap()
				.into_rgba8();
		assert_eq!(decoded, img);
	}

	#[test]
	fn process_lossless_16bit_fallback_to_png() {
		let mut img = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::new(16, 16);
		for (x, y, p) in img.enumerate_pixels_mut() {
			*p = image::Rgba([x as u16 * 4096, y as u16 * 4096, 32768, 65535]);
		}
		let mut src = vec![];
		image::DynamicImage::ImageRgba16(img.clone())
			.write_to(&mut std::io::Cursor::new(&mut src), image::ImageFormat::Png)
			.unwrap();
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/png");
		assert_eq!(encoded.ext, ".png");
		let decoded =
			image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Png).unwrap();
		assert!(matches!(decoded, image::DynamicImage::ImageRgba16(_)));
		assert_eq!(decoded.into_rgba16(), img);
	}

	#[test]
	fn process_lossless_grayscale_fallback_to_png() {
		let mut img = image::GrayImage::new(16, 16);
		for (x, y, p) in img.enumerate_pixels_mut() {
			*p = image::Luma([x as u8 * 16 + y as u8]);
		}
		let mut src = vec![];
		image::DynamicImage::ImageLuma8(img.clone())
			.write_to(&mut std::io::Cursor::new(&mut src), image::ImageFormat::Png)
			.unwrap();
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/png");
		assert_eq!(encoded.ext, ".png");
		let decoded =
			image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Png).unwrap();
		assert!(matches!(decoded, image::DynamicImage::ImageLuma8(_)));
		assert_eq!(decoded.into_luma8(), img);
	}

	fn badge_options() -> ProcessOptions {
		ProcessOptions {
			badge: true,
			..Default::default()
		}
	}

	#[test]
	fn process_badge_high_entropy() {
		let mut img = image::RgbaImage::new(100, 100);
		for (x, y, p) in img.enumerate_pixels_mut() {
			*p = image::Rgba([x as u8, y as u8, 128, 255]);
		}
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(&png_bytes(img), &badge_options())
			.unwrap();
		assert_eq!(encoded.content_type, "image/png");
		assert_eq!(encoded.ext, ".png");
		assert!(!encoded.bytes.is_empty());
	}

	#[test]
	fn process_badge_low_entropy_is_skipped() {
		let img = image::RgbaImage::from_pixel(96, 96, image::Rgba([128, 128, 128, 255]));
		let processor = Processor::new(ProcessorConfig::default());
		let err = processor
			.process(&png_bytes(img), &badge_options())
			.unwrap_err();
		assert_eq!(err.kind, ProcessErrorKind::BadgeSkipped);
	}

	#[test]
	fn process_badge_sparse_shape_is_not_skipped() {
		// 透明な背景に約 9% の白い四角形を置く。
		// entropy は約 0.47 となり、sharp と同じくスキップされない。
		let mut img = image::RgbaImage::from_pixel(100, 100, image::Rgba([0, 0, 0, 0]));
		for x in 35..65 {
			for y in 35..65 {
				img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
			}
		}
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(&png_bytes(img), &badge_options())
			.unwrap();
		assert_eq!(encoded.content_type, "image/png");
		// 透過情報が保持されていることも確認する
		let decoded = image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Png)
			.unwrap()
			.into_luma_alpha8();
		assert!(
			decoded.pixels().any(|p| p.0[1] > 0),
			"badge should contain opaque pixels"
		);
		assert!(
			decoded.pixels().any(|p| p.0[1] == 0),
			"badge should contain transparent pixels"
		);
	}

	#[test]
	fn default_font_family_does_not_depend_on_db_order() {
		let cfg = ProcessorConfig {
			load_system_fonts: false,
			..Default::default()
		};
		let fonts = build_fonts(&cfg);
		assert!(!fonts.default_family.is_empty());
		assert!(fonts
			.db
			.faces()
			.any(|f| f.families.iter().any(|(n, _)| *n == fonts.default_family)));
	}

	/// 赤い四角を1つ描いた 1 ページの PDF。
	fn minimal_pdf() -> Vec<u8> {
		let content = b"1 0 0 rg 10 10 80 60 re f";
		let objects = [
			"<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
			"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
			"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 80] /Contents 4 0 R >>".to_owned(),
			format!(
				"<< /Length {} >>\nstream\n{}\nendstream",
				content.len(),
				std::str::from_utf8(content).unwrap()
			),
		];
		let mut pdf = b"%PDF-1.4\n".to_vec();
		let mut offsets = vec![];
		for (i, obj) in objects.iter().enumerate() {
			offsets.push(pdf.len());
			pdf.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", i + 1, obj).as_bytes());
		}
		let xref = pdf.len();
		pdf.extend_from_slice(
			format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
		);
		for offset in offsets {
			pdf.extend_from_slice(format!("{:010} 00000 n \n", offset).as_bytes());
		}
		pdf.extend_from_slice(
			format!(
				"trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
				objects.len() + 1,
				xref
			)
			.as_bytes(),
		);
		pdf
	}

	#[test]
	fn process_pdf_with_static_and_badge() {
		// image クレートで判定できない形式も、static・badge で処理できること。
		let src = minimal_pdf();
		let processor = Processor::new(ProcessorConfig::default());
		for (r#static, badge) in [(false, false), (true, false), (false, true)] {
			let opts = ProcessOptions {
				r#static,
				badge,
				content_type_hint: Some("application/pdf".to_owned()),
				..Default::default()
			};
			let encoded = processor
				.process(&src, &opts)
				.unwrap_or_else(|e| panic!("static={static} badge={badge}: {e}"));
			// PDF のページ外 (描画の無い部分) は透過になるため WebP で出力される。
			let expected = if badge { "image/png" } else { "image/webp" };
			assert_eq!(encoded.content_type, expected);
		}
	}

	#[test]
	fn process_unknown_format_with_static_keeps_error() {
		let processor = Processor::new(ProcessorConfig::default());
		let opts = ProcessOptions {
			r#static: true,
			..Default::default()
		};
		let err = processor.process(b"not an image", &opts).unwrap_err();
		// 修正前と同じく encode_single のデコードエラーを返す。
		assert_eq!(err.code, "DecodeError");
	}

	/// 赤・緑・青の 3 フレーム (8x8、各 100ms、無限ループ) のアニメーション JPEG XL。
	/// ImageMagick で作った GIF を libjxl の cjxl で可逆変換したもの。
	const ANIMATED_JXL: &[u8] = &[
		0xff, 0x0a, 0x41, 0x04, 0x01, 0x08, 0x28, 0x2e, 0x09, 0x08, 0x00, 0x2a, 0x00, 0x00, 0x38,
		0x00, 0x4b, 0x18, 0x8b, 0x15, 0x80, 0x5d, 0xd6, 0x7f, 0x14, 0x29, 0x4f, 0x4d, 0xfc, 0x01,
		0x08, 0x00, 0x2a, 0x00, 0x00, 0x38, 0x00, 0x4b, 0x18, 0x8b, 0x15, 0x80, 0x5d, 0xd6, 0x7f,
		0xc2, 0xa3, 0x4d, 0x4d, 0xfc, 0x01, 0x08, 0x00, 0x2a, 0x04, 0x00, 0x38, 0x00, 0x4b, 0x18,
		0x8b, 0x15, 0x80, 0x5d, 0xd6, 0x7f, 0x8c, 0x01, 0x4b, 0x4d, 0xfc, 0x01,
	];

	fn jxl_options(r#static: bool, badge: bool) -> ProcessOptions {
		ProcessOptions {
			r#static,
			badge,
			content_type_hint: Some("image/jxl".to_owned()),
			..Default::default()
		}
	}

	#[test]
	fn process_animated_jxl_keeps_animation() {
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(ANIMATED_JXL, &jxl_options(false, false))
			.unwrap();
		assert_eq!(encoded.content_type, "image/webp");
		assert_eq!(encoded.stats.anim.map(|a| a.frames), Some(3));
	}

	#[test]
	fn process_animated_jxl_static_is_first_frame() {
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(ANIMATED_JXL, &jxl_options(true, false))
			.unwrap();
		assert_eq!(encoded.content_type, "image/jpeg");
		assert!(encoded.stats.anim.is_none());
		// 先頭のフレーム (赤) の静止画になる。
		let decoded = image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Jpeg)
			.unwrap()
			.into_rgb8();
		let p = decoded.get_pixel(4, 4).0;
		assert!(p[0] > 200 && p[1] < 60 && p[2] < 60, "{p:?}");
	}

	#[test]
	fn process_animated_jxl_badge_is_png() {
		let processor = Processor::new(ProcessorConfig::default());
		let result = processor.process(ANIMATED_JXL, &jxl_options(false, true));
		// 単色の画像は badge では BadgeSkipped になる。アニメーションの WebP にならないことを確かめる。
		match result {
			Ok(encoded) => assert_eq!(encoded.content_type, "image/png"),
			Err(e) => assert_eq!(e.kind, ProcessErrorKind::BadgeSkipped),
		}
	}

	#[test]
	fn svg_text_renders_without_system_fonts() {
		let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32"><text x="0" y="20" font-family="sans-serif">Ab</text></svg>"#;
		let processor = Processor::new(ProcessorConfig {
			load_system_fonts: false,
			..Default::default()
		});
		let encoded = processor.process(svg, &ProcessOptions::default()).unwrap();
		assert_eq!(encoded.content_type, "image/webp");
	}

	#[test]
	fn unknown_format_is_unsupported() {
		let processor = Processor::new(ProcessorConfig::default());
		let err = processor
			.process(b"not an image", &ProcessOptions::default())
			.unwrap_err();
		assert_eq!(err.kind, ProcessErrorKind::Unsupported);
	}

	fn rgb_icc_profile() -> Vec<u8> {
		use lcms2::{CIExyY, CIExyYTRIPLE, ToneCurve};
		// Adobe RGB 相当のプロファイル。sRGB とは緑の原色が異なる。
		let white = CIExyY {
			x: 0.3127,
			y: 0.3290,
			Y: 1.0,
		};
		let primaries = CIExyYTRIPLE {
			Red: CIExyY {
				x: 0.64,
				y: 0.33,
				Y: 1.0,
			},
			Green: CIExyY {
				x: 0.21,
				y: 0.71,
				Y: 1.0,
			},
			Blue: CIExyY {
				x: 0.15,
				y: 0.06,
				Y: 1.0,
			},
		};
		let curve = ToneCurve::new(2.2);
		let curves = [&curve, &curve, &curve];
		lcms2::Profile::new_rgb(&white, &primaries, &curves)
			.unwrap()
			.icc()
			.unwrap()
	}

	fn gray_icc_profile() -> Vec<u8> {
		use lcms2::{CIExyY, ToneCurve};
		let white = CIExyY {
			x: 0.3127,
			y: 0.3290,
			Y: 1.0,
		};
		let curve = ToneCurve::new(2.2);
		lcms2::Profile::new_gray(&white, &curve)
			.unwrap()
			.icc()
			.unwrap()
	}

	fn png_with_icc(
		data: &[u8],
		width: u32,
		height: u32,
		color: image::ExtendedColorType,
		icc: &[u8],
	) -> Vec<u8> {
		use image::ImageEncoder;
		let mut out = vec![];
		let mut encoder = image::codecs::png::PngEncoder::new(&mut out);
		encoder.set_icc_profile(icc.to_vec()).unwrap();
		encoder.write_image(data, width, height, color).unwrap();
		out
	}

	fn jpeg_with_icc(img: &image::RgbImage, icc: &[u8]) -> Vec<u8> {
		use image::ImageEncoder;
		let mut out = vec![];
		let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95);
		encoder.set_icc_profile(icc.to_vec()).unwrap();
		encoder
			.write_image(
				img.as_raw(),
				img.width(),
				img.height(),
				image::ExtendedColorType::Rgb8,
			)
			.unwrap();
		out
	}

	fn webp_icc(bytes: &[u8]) -> Option<Vec<u8>> {
		use image::ImageDecoder;
		let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).unwrap();
		decoder.icc_profile().unwrap()
	}

	fn jpeg_icc(bytes: &[u8]) -> Option<Vec<u8>> {
		use image::ImageDecoder;
		let mut decoder = image::codecs::jpeg::JpegDecoder::new(Cursor::new(bytes)).unwrap();
		decoder.icc_profile().unwrap()
	}

	fn png_icc(bytes: &[u8]) -> Option<Vec<u8>> {
		use image::ImageDecoder;
		let mut decoder = image::codecs::png::PngDecoder::new(Cursor::new(bytes)).unwrap();
		decoder.icc_profile().unwrap()
	}

	#[test]
	fn process_lossless_preserves_icc_profile() {
		let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([32, 200, 64, 255]));
		let icc = rgb_icc_profile();
		let src = png_with_icc(
			img.as_raw(),
			img.width(),
			img.height(),
			image::ExtendedColorType::Rgba8,
			&icc,
		);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/webp");
		assert_eq!(webp_icc(&encoded.bytes).as_deref(), Some(icc.as_slice()));
		let decoded = image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::WebP)
			.unwrap()
			.into_rgba8();
		assert_eq!(decoded, img);
	}

	#[test]
	fn process_lossless_preserves_icc_profile_in_png() {
		let img = image::GrayImage::from_pixel(8, 8, image::Luma([123]));
		let icc = gray_icc_profile();
		let src = png_with_icc(
			img.as_raw(),
			img.width(),
			img.height(),
			image::ExtendedColorType::L8,
			&icc,
		);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/png");
		assert_eq!(png_icc(&encoded.bytes).as_deref(), Some(icc.as_slice()));
		let decoded =
			image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Png).unwrap();
		assert_eq!(decoded.into_luma8(), img);
	}

	#[test]
	fn process_lossless_preserves_jpeg_icc_profile() {
		let img = image::RgbImage::from_pixel(8, 8, image::Rgb([32, 200, 64]));
		let icc = rgb_icc_profile();
		let src = jpeg_with_icc(&img, &icc);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/webp");
		assert_eq!(webp_icc(&encoded.bytes).as_deref(), Some(icc.as_slice()));
	}

	fn jpeg_app1_exif_orientation(orientation: u16) -> Vec<u8> {
		let mut exif = Vec::new();
		exif.extend_from_slice(b"Exif\0\0");
		exif.extend_from_slice(b"II");
		exif.extend_from_slice(&0x002Au16.to_le_bytes());
		exif.extend_from_slice(&8u32.to_le_bytes());
		exif.extend_from_slice(&1u16.to_le_bytes()); // entry count
		exif.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
		exif.extend_from_slice(&3u16.to_le_bytes()); // SHORT
		exif.extend_from_slice(&1u32.to_le_bytes()); // count
		exif.extend_from_slice(&(orientation as u32).to_le_bytes());
		exif.extend_from_slice(&0u32.to_le_bytes()); // next IFD
		let len = exif.len() + 2;
		let mut app1 = Vec::new();
		app1.extend_from_slice(&[0xFF, 0xE1]);
		app1.extend_from_slice(&(len as u16).to_be_bytes());
		app1.extend_from_slice(&exif);
		app1
	}

	fn jpeg_with_icc_and_orientation(
		img: &image::GrayImage,
		icc: &[u8],
		orientation: u16,
	) -> Vec<u8> {
		use image::ImageEncoder;
		let mut jpeg = vec![];
		let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95);
		encoder.set_icc_profile(icc.to_vec()).unwrap();
		encoder
			.write_image(
				img.as_raw(),
				img.width(),
				img.height(),
				image::ExtendedColorType::L8,
			)
			.unwrap();
		let app1 = jpeg_app1_exif_orientation(orientation);
		let mut out = Vec::with_capacity(jpeg.len() + app1.len());
		out.extend_from_slice(&jpeg[..2]); // SOI
		out.extend_from_slice(&app1);
		out.extend_from_slice(&jpeg[2..]);
		out
	}

	#[test]
	fn process_lossless_gray_icc_jpeg_with_orientation_fallback_to_png() {
		let img = image::GrayImage::from_pixel(8, 8, image::Luma([123]));
		let icc = gray_icc_profile();
		let src = jpeg_with_icc_and_orientation(&img, &icc, 6);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/png");
		assert_eq!(png_icc(&encoded.bytes).as_deref(), Some(icc.as_slice()));
		let decoded =
			image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Png).unwrap();
		assert!(matches!(decoded, DynamicImage::ImageLuma8(_)));
	}

	#[test]
	fn process_lossy_converts_icc_to_srgb() {
		let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([32, 200, 64, 255]));
		let icc = rgb_icc_profile();
		let src = png_with_icc(
			img.as_raw(),
			img.width(),
			img.height(),
			image::ExtendedColorType::Rgba8,
			&icc,
		);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					// 透過の無い画像は JPEG で出力する (フォーク独自)。
					jpeg_quality: Some(100),
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/jpeg");
		assert_eq!(jpeg_icc(&encoded.bytes), None);
		let decoded = image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Jpeg)
			.unwrap()
			.into_rgba8();
		let expected = crate::color::convert_to_srgb(DynamicImage::ImageRgba8(img.clone()), &icc)
			.unwrap()
			.into_rgba8();
		assert_ne!(expected, img);
		for (actual, expected) in decoded.pixels().zip(expected.pixels()) {
			for channel in 0..4 {
				let diff = (actual.0[channel] as i32 - expected.0[channel] as i32).abs();
				assert!(diff <= 8, "{actual:?} vs {expected:?}");
			}
		}
	}
	#[test]
	fn process_lossy_converts_jpeg_icc_to_srgb() {
		// JPEG は turbojpeg でデコードする (フォーク独自) ため、その経路でも変換されることを確かめる。
		let img = image::RgbImage::from_pixel(8, 8, image::Rgb([32, 200, 64]));
		let icc = rgb_icc_profile();
		let src = jpeg_with_icc(&img, &icc);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					jpeg_quality: Some(100),
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/jpeg");
		assert_eq!(jpeg_icc(&encoded.bytes), None);
		let decoded = image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Jpeg)
			.unwrap()
			.into_rgb8();
		let source = image::load_from_memory_with_format(&src, image::ImageFormat::Jpeg).unwrap();
		let expected = crate::color::convert_to_srgb(source, &icc)
			.unwrap()
			.into_rgb8();
		assert_ne!(expected, img);
		for (actual, expected) in decoded.pixels().zip(expected.pixels()) {
			for channel in 0..3 {
				let diff = (actual.0[channel] as i32 - expected.0[channel] as i32).abs();
				assert!(diff <= 8, "{actual:?} vs {expected:?}");
			}
		}
	}

	#[test]
	fn process_lossy_converts_gray_icc_to_srgb() {
		let img = image::GrayImage::from_pixel(8, 8, image::Luma([123]));
		let icc = gray_icc_profile();
		let src = png_with_icc(
			img.as_raw(),
			img.width(),
			img.height(),
			image::ExtendedColorType::L8,
			&icc,
		);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					// 透過の無い画像は JPEG で出力する (フォーク独自)。
					jpeg_quality: Some(100),
					..Default::default()
				},
			)
			.unwrap();
		let decoded = image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Jpeg)
			.unwrap()
			.into_rgba8();
		let expected = crate::color::convert_to_srgb(DynamicImage::ImageLuma8(img), &icc)
			.unwrap()
			.into_rgba8();
		assert_eq!(decoded.get_pixel(0, 0).0[3], 255);
		for (actual, expected) in decoded.pixels().zip(expected.pixels()) {
			for channel in 0..4 {
				let diff = (actual.0[channel] as i32 - expected.0[channel] as i32).abs();
				assert!(diff <= 8, "{actual:?} vs {expected:?}");
			}
		}
	}
	#[test]
	fn process_lossy_converts_gray16_icc_to_srgb() {
		let img = image::ImageBuffer::<image::Luma<u16>, Vec<u16>>::from_pixel(
			8,
			8,
			image::Luma([12345u16]),
		);
		let raw: Vec<u8> = img
			.as_raw()
			.iter()
			.flat_map(|value| value.to_ne_bytes())
			.collect();
		let icc = gray_icc_profile();
		let src = png_with_icc(
			&raw,
			img.width(),
			img.height(),
			image::ExtendedColorType::L16,
			&icc,
		);
		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&src,
				&ProcessOptions {
					// 透過の無い画像は JPEG で出力する (フォーク独自)。
					jpeg_quality: Some(100),
					..Default::default()
				},
			)
			.unwrap();
		let decoded = image::load_from_memory_with_format(&encoded.bytes, image::ImageFormat::Jpeg)
			.unwrap()
			.into_rgba8();
		let expected = crate::color::convert_to_srgb(DynamicImage::ImageLuma16(img), &icc)
			.unwrap()
			.into_rgba8();
		for (actual, expected) in decoded.pixels().zip(expected.pixels()) {
			for channel in 0..4 {
				let diff = (actual.0[channel] as i32 - expected.0[channel] as i32).abs();
				assert!(diff <= 8, "{actual:?} vs {expected:?}");
			}
		}
	}
	#[test]
	fn process_lossless_animation_preserves_icc_profile() {
		let icc = rgb_icc_profile();
		let frame = image::RgbaImage::from_pixel(8, 8, image::Rgba([32, 200, 64, 255]));
		let mut config = webp::WebPConfig::new().unwrap();
		config.lossless = 1;
		let mut encoder = webp::AnimEncoder::new(8, 8, &config);
		encoder.set_loop_count(0);
		let first_img = DynamicImage::ImageRgba8(frame.clone());
		let second_img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
			8,
			8,
			image::Rgba([200, 32, 64, 255]),
		));
		let first = crate::img::image_to_frame(&first_img, 0).unwrap();
		let second = crate::img::image_to_frame(&second_img, 100).unwrap();
		encoder.add_frame(first).unwrap();
		encoder.add_frame(second).unwrap();
		let source = crate::color::embed_webp_icc(&encoder.encode(), &icc).unwrap();
		assert_eq!(webp_icc(&source).as_deref(), Some(icc.as_slice()));
		assert!(image::codecs::webp::WebPDecoder::new(Cursor::new(&source))
			.unwrap()
			.has_animation());

		let processor = Processor::new(ProcessorConfig::default());
		let encoded = processor
			.process(
				&source,
				&ProcessOptions {
					lossless: true,
					..Default::default()
				},
			)
			.unwrap();
		assert_eq!(encoded.content_type, "image/webp");
		assert_eq!(webp_icc(&encoded.bytes).as_deref(), Some(icc.as_slice()));
		let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(&encoded.bytes)).unwrap();
		assert!(decoder.has_animation());
	}
}
