//! Image attachments: detection, normalization, resizing, and helpers for
//! model content blocks.

use std::borrow::Cow;
use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, RgbImage};
use serde::{Deserialize, Serialize};

pub const SUPPORTED_MIME_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
];
const DEFAULT_RESIZE: ResizeOptions = ResizeOptions {
    max_width: 2000,
    max_height: 2000,
    max_bytes: 4_718_592, // 4.5 MiB base64 payload
    jpeg_quality: 80,
};
/// Pi charges a conservative ~4800 characters per image when estimating tokens.
pub const ESTIMATED_IMAGE_CHARS: usize = 4_800;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBlock {
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    pub data: String,
}

impl ImageBlock {
    pub fn new(mime_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            mime_type: mime_type.into(),
            data: data.into(),
        }
    }

    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.data)
    }

    pub fn expected_bytes(&self) -> usize {
        self.data.trim_end_matches('=').len() * 3 / 4
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ResizeOptions {
    pub max_width: u32,
    pub max_height: u32,
    /// Exclusive upper bound on the base64-encoded payload size.
    pub max_bytes: usize,
    /// Maximum JPEG quality to try when re-encoding.
    pub jpeg_quality: u8,
}

impl Default for ResizeOptions {
    fn default() -> Self {
        DEFAULT_RESIZE
    }
}

#[derive(Debug, Clone)]
pub struct ProcessedImage {
    pub data: String,
    pub mime_type: String,
    pub hints: Vec<String>,
    pub width: u32,
    pub height: u32,
    pub original_width: u32,
    pub original_height: u32,
    pub was_resized: bool,
    pub converted_from: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ProcessImageError {
    Unsupported(String),
    TooLarge,
    Undecodable,
}

impl ProcessImageError {
    pub fn message(&self) -> String {
        match self {
            Self::Unsupported(mime) => format!(
                "[Image omitted: could not convert {mime} to a supported inline image format.]"
            ),
            Self::TooLarge => {
                "[Image omitted: could not be resized below the inline image size limit.]".into()
            }
            Self::Undecodable => {
                "[Image omitted: could not be decoded as a supported inline image format.]".into()
            }
        }
    }
}

/// Detect a supported image type from magic bytes, mirroring pi's sniffer.
pub fn detect_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return (bytes.get(3).copied() != Some(0xf7)).then_some("image/jpeg");
    }
    const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.starts_with(&PNG_SIGNATURE) {
        return Some("image/png");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
}

pub fn detect_file_mime(path: &Path) -> Option<&'static str> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = [0_u8; 64];
    let read = std::io::Read::read(&mut file, &mut buffer).ok()?;
    detect_mime(&buffer[..read])
}

fn base_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
}

fn normalize_mime(mime: &str) -> Option<&'static str> {
    match base_mime(mime).as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .ok()?;
    Some(bytes)
}

fn encode_jpeg(image: &RgbImage, quality: u8) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, quality)
        .encode_image(image)
        .ok()?;
    Some(bytes)
}

fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    image::load_from_memory(bytes).ok()
}

fn has_transparency(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageLumaA8(image) => image.pixels().any(|pixel| pixel[1] != u8::MAX),
        DynamicImage::ImageRgba8(image) => image.pixels().any(|pixel| pixel[3] != u8::MAX),
        DynamicImage::ImageLumaA16(image) => image.pixels().any(|pixel| pixel[1] != u16::MAX),
        DynamicImage::ImageRgba16(image) => image.pixels().any(|pixel| pixel[3] != u16::MAX),
        _ => image.has_alpha(),
    }
}

fn fitting_jpeg(image: &DynamicImage, options: ResizeOptions) -> Option<Vec<u8>> {
    let rgb;
    let image = if let Some(image) = image.as_rgb8() {
        image
    } else {
        rgb = image.to_rgb8();
        &rgb
    };
    let max_quality = options.jpeg_quality.clamp(1, 100);
    std::iter::once(max_quality)
        .chain(
            [85, 70, 55, 40]
                .into_iter()
                .filter(|&quality| quality < max_quality),
        )
        .filter_map(|quality| encode_jpeg(image, quality))
        .find(|bytes| bytes_base64_size(bytes.len()) < options.max_bytes)
}

pub fn process_image(
    bytes: &[u8],
    mime_type: &str,
    auto_resize: bool,
    options: ResizeOptions,
) -> Result<ProcessedImage, ProcessImageError> {
    // An MCP server or clipboard may supply a stale or generic MIME type.
    let mime_type = detect_mime(bytes).unwrap_or(mime_type);
    let normalized_mime = normalize_mime(mime_type);
    let image = decode(bytes).ok_or_else(|| {
        if normalized_mime.is_some() {
            ProcessImageError::Undecodable
        } else {
            ProcessImageError::Unsupported(base_mime(mime_type))
        }
    })?;
    let (normalized_bytes, normalized_mime, converted_from) = match normalized_mime {
        Some(mime) => (Cow::Borrowed(bytes), mime, None),
        None => {
            let mime = base_mime(mime_type);
            let Some(png) = encode_png(&image) else {
                return Err(ProcessImageError::Unsupported(mime));
            };
            (Cow::Owned(png), "image/png", Some(mime))
        }
    };

    let original_width = image.width();
    let original_height = image.height();
    if !auto_resize
        || (original_width <= options.max_width
            && original_height <= options.max_height
            && bytes_base64_size(normalized_bytes.len()) < options.max_bytes)
    {
        return Ok(ProcessedImage {
            data: BASE64.encode(&normalized_bytes),
            mime_type: normalized_mime.to_owned(),
            hints: conversion_hint(
                converted_from.as_deref(),
                auto_resize.then_some(normalized_mime),
            ),
            width: original_width,
            height: original_height,
            original_width,
            original_height,
            was_resized: false,
            converted_from,
        });
    }

    if options.max_width == 0 || options.max_height == 0 {
        return Err(ProcessImageError::TooLarge);
    }
    // Scale both axes from the original, rounding only once. Rounding an
    // intermediate width-constrained size can distort a height-limited image.
    let scale = (options.max_width as f64 / original_width as f64)
        .min(options.max_height as f64 / original_height as f64)
        .min(1.0);
    let mut current_width = ((original_width as f64 * scale).round() as u32).max(1);
    let mut current_height = ((original_height as f64 * scale).round() as u32).max(1);
    let mut jpeg_allowed = None;
    loop {
        let resized;
        let candidate = if (current_width, current_height) == (original_width, original_height) {
            &image
        } else {
            resized = image.resize_exact(current_width, current_height, FilterType::Lanczos3);
            &resized
        };
        let encoded = encode_png(candidate)
            .filter(|bytes| bytes_base64_size(bytes.len()) < options.max_bytes)
            .map(|bytes| ("image/png", bytes))
            .or_else(|| {
                // Only discard an alpha channel if the source is fully opaque.
                if *jpeg_allowed.get_or_insert_with(|| !has_transparency(&image)) {
                    fitting_jpeg(candidate, options).map(|bytes| ("image/jpeg", bytes))
                } else {
                    None
                }
            });
        if let Some((candidate_mime, candidate_bytes)) = encoded {
            return Ok(ProcessedImage {
                data: BASE64.encode(&candidate_bytes),
                mime_type: candidate_mime.to_owned(),
                hints: conversion_hint(converted_from.as_deref(), Some(candidate_mime)),
                width: current_width,
                height: current_height,
                original_width,
                original_height,
                was_resized: true,
                converted_from,
            });
        }
        if current_width <= 1 && current_height <= 1 {
            return Err(ProcessImageError::TooLarge);
        }
        let next_width = if current_width <= 1 {
            1
        } else {
            ((current_width as f64 * 0.75).floor() as u32).max(1)
        };
        let next_height = if current_height <= 1 {
            1
        } else {
            ((current_height as f64 * 0.75).floor() as u32).max(1)
        };
        if next_width == current_width && next_height == current_height {
            return Err(ProcessImageError::TooLarge);
        }
        current_width = next_width;
        current_height = next_height;
    }
}

fn bytes_base64_size(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

fn conversion_hint(from: Option<&str>, to: Option<&str>) -> Vec<String> {
    let mut hints = Vec::new();
    if let (Some(from), Some(to)) = (from, to)
        && from != to
    {
        hints.push(format!("[Image converted from {from} to {to}.]"));
    }
    hints
}

impl ProcessedImage {
    pub fn hints_with_dimensions(&self) -> Vec<String> {
        let mut hints = self.hints.clone();
        if (self.original_width, self.original_height) != (self.width, self.height)
            && self.width > 0
            && self.height > 0
        {
            // Rounding and the one-pixel minimum can give the axes very
            // different scale factors, especially on thin screenshots.
            let scale_x = self.original_width as f64 / self.width as f64;
            let scale_y = self.original_height as f64 / self.height as f64;
            let mapping = if scale_x == scale_y {
                format!("Multiply coordinates by {scale_x:.2}")
            } else {
                format!("Multiply x by {scale_x:.4} and y by {scale_y:.4}")
            };
            hints.push(format!(
                "[Image: original {}x{}, displayed at {}x{}. {mapping} to map to original image.]",
                self.original_width, self.original_height, self.width, self.height
            ));
        }
        hints
    }

    pub fn block(&self) -> ImageBlock {
        ImageBlock::new(self.mime_type.clone(), self.data.clone())
    }
}

pub fn process_file(
    path: &Path,
    auto_resize: bool,
    options: ResizeOptions,
) -> std::result::Result<ProcessedImage, String> {
    let mime = detect_file_mime(path).ok_or_else(|| "not a supported image file".to_owned())?;
    let bytes = std::fs::read(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    process_image(&bytes, mime, auto_resize, options).map_err(|error| error.message())
}

pub fn normalize_tool_images(images: Vec<ImageBlock>, auto_resize: bool) -> Vec<ImageBlock> {
    normalize_tool_images_with_hints(images, auto_resize, &mut Vec::new())
}

pub(crate) fn normalize_tool_images_with_hints(
    images: Vec<ImageBlock>,
    auto_resize: bool,
    hints: &mut Vec<String>,
) -> Vec<ImageBlock> {
    let mut normalized = Vec::with_capacity(images.len());
    for image in images {
        let result = BASE64
            .decode(image.data.as_bytes())
            .map_err(|_| ProcessImageError::Undecodable)
            .and_then(|bytes| {
                process_image(
                    &bytes,
                    &image.mime_type,
                    auto_resize,
                    ResizeOptions::default(),
                )
            });
        match result {
            Ok(processed) => {
                hints.extend(processed.hints_with_dimensions());
                normalized.push(ImageBlock::new(processed.mime_type, processed.data));
            }
            Err(error) => hints.push(error.message()),
        }
    }
    normalized
}

/// Normalize provider/model modality names to pi-style `["text", "image"]`.
pub fn normalize_input_modalities(modalities: &[String]) -> Vec<String> {
    let mut input = vec!["text".to_owned()];
    if modalities.iter().any(|modality| {
        let lower = modality.to_ascii_lowercase();
        lower == "image" || lower.starts_with("image/")
    }) {
        input.push("image".to_owned());
    }
    input
}

/// Conservative fallback when a cached catalog entry predates input modality
/// metadata. Matches model families known to accept images.
pub fn inferred_input_modalities(provider: &str, id: &str) -> Vec<String> {
    let id = id.to_ascii_lowercase();
    let has_image = match provider {
        "openai" | "openai-plan" => {
            id.starts_with("gpt-4o")
                || id.starts_with("gpt-4.1")
                || id.starts_with("gpt-4.5")
                || id.starts_with("gpt-5")
                || id.starts_with("gpt-6")
                || id.starts_with("chat-latest")
                || id.starts_with("o3")
                || id.starts_with("o4")
        }
        "openrouter" | "bifrost" => {
            id.contains("claude")
                || id.contains("gpt-4")
                || id.contains("gpt-5")
                || id.contains("gpt-6")
                || id.contains("gemini")
                || id.contains("qwen")
                || id.contains("vision")
                || id.contains("pixtral")
                || id.contains("llava")
                || id.contains("grok")
                || id.contains("kimi")
                || id.contains("glm")
                || id.contains("mistral-large")
                || id.contains("minimax")
        }
        "abliteration" => {
            id == "arlen-1"
                || id == "abliterated-model"
                || id.starts_with("abliterated-model-large-flash")
        }
        "llamacpp" => {
            id.contains("llava")
                || id.contains("vision")
                || id.contains("-vl")
                || id.contains("vl-")
                || id.contains("pixtral")
                || id.contains("gemma-3")
                || id.contains("gemma-4")
                || id.contains("internvl")
                || id.contains("minicpm-v")
                || id.contains("moondream")
        }
        "opencode-go" => {
            id.contains("claude")
                || id.contains("gpt")
                || id.contains("gemini")
                || id.contains("qwen")
                || id.contains("kimi")
                || id.contains("glm")
                || id.contains("minimax")
                || id.contains("deepseek")
                || id.contains("mimo")
                || id.contains("mistral")
        }
        _ => false,
    };
    if has_image {
        vec!["text".into(), "image".into()]
    } else {
        vec!["text".into()]
    }
}

#[derive(Debug, Default)]
pub struct PromptImages {
    pub images: Vec<ImageBlock>,
    pub hints: Vec<String>,
}

impl PromptImages {
    pub(crate) fn into_prompt(self, mut text: String) -> (String, Vec<ImageBlock>) {
        if !self.hints.is_empty() {
            text.push_str("\n\n");
            text.push_str(&self.hints.join("\n"));
        }
        (text, self.images)
    }
}

/// Preserve the shell quoting used by file completion and clipboard paths,
/// without treating contractions as quotes or Markdown headings as comments.
fn prompt_tokens(text: &str) -> Vec<String> {
    let mut input = String::with_capacity(text.len());
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && quote != Some('\'') {
            input.push(ch);
            if let Some(next) = chars.next() {
                input.push(next);
            }
            continue;
        }
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() {
            if ch == '#'
                || (ch == '\''
                    && input.ends_with(char::is_alphanumeric)
                    && chars.peek().is_some_and(|c| c.is_alphanumeric()))
            {
                input.push('\\');
            } else if matches!(ch, '\'' | '"') {
                quote = Some(ch);
            }
        }
        input.push(ch);
    }
    shell_words::split(&input)
        .unwrap_or_else(|_| text.split_whitespace().map(str::to_owned).collect())
}

/// Extract `@path` mentions and bare image paths. Processing failures become text hints.
pub fn extract_prompt_images(text: &str, cwd: &Path) -> PromptImages {
    use std::collections::HashSet;
    let mut images = Vec::new();
    let mut hints = Vec::new();
    let mut seen = HashSet::new();
    for token in prompt_tokens(text) {
        let path_token = token.strip_prefix('@').unwrap_or(&token);
        if path_token.is_empty() || token.starts_with('-') {
            continue;
        }
        let path = if let Some(rest) = path_token.strip_prefix("~/") {
            directories::BaseDirs::new()
                .map(|dirs| dirs.home_dir().join(rest))
                .unwrap_or_else(|| Path::new(path_token).to_path_buf())
        } else {
            let path = Path::new(path_token);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            }
        };
        if !path.is_file() {
            continue;
        }
        let Some(mime) = detect_file_mime(&path) else {
            continue;
        };
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.insert(canonical) {
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                hints.push(format!(
                    "[Image {} could not be read: {error}]",
                    path.display()
                ));
                continue;
            }
        };
        match process_image(&bytes, mime, true, ResizeOptions::default()) {
            Ok(processed) => {
                hints.extend(processed.hints_with_dimensions());
                images.push(ImageBlock::new(processed.mime_type, processed.data));
            }
            Err(error) => hints.push(error.message()),
        }
    }
    PromptImages { images, hints }
}

/// Keep the clipboard image available for later submission and history edits.
/// `tempfile` creates a private file exclusively, even in a shared temp directory.
pub(crate) fn save_clipboard_image(
    bytes: &[u8],
    mime_type: &str,
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;

    let suffix = match detect_mime(bytes).unwrap_or(mime_type) {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        _ => ".png",
    };
    let mut file = tempfile::Builder::new()
        .prefix("qw-clipboard-")
        .suffix(suffix)
        .tempfile()?;
    file.write_all(bytes)?;
    let (_, path) = file.keep()?;
    Ok(path)
}

/// Read an image (or file paths / text) from the system clipboard for Ctrl+V.
/// Returns bytes+mime for images, or text to insert into the editor.
pub enum ClipboardPaste {
    Image { bytes: Vec<u8>, mime_type: String },
    Text(String),
}

pub fn read_clipboard_paste() -> Option<ClipboardPaste> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value == "wayland");
    if wayland && let Some(image) = clipboard_image_wayland() {
        return Some(image);
    }
    if let Some(image) = clipboard_image_xclip() {
        return Some(image);
    }
    clipboard_text().map(ClipboardPaste::Text)
}

fn parse_mime_list_output(text: &str) -> Option<String> {
    let types = text
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    for preferred in SUPPORTED_MIME_TYPES {
        if let Some(found) = types.iter().find(|value| {
            value
                .split(';')
                .next()
                .unwrap_or(value)
                .trim()
                .eq_ignore_ascii_case(preferred)
        }) {
            return Some((*found).to_owned());
        }
    }
    types
        .iter()
        .find(|value| value.to_ascii_lowercase().starts_with("image/"))
        .map(|value| (*value).to_owned())
}

fn clipboard_image_wayland() -> Option<ClipboardPaste> {
    let list = std::process::Command::new("wl-paste")
        .args(["--list-types"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !list.status.success() {
        return None;
    }
    let mime = parse_mime_list_output(&String::from_utf8_lossy(&list.stdout))?;
    let data = std::process::Command::new("wl-paste")
        .args(["--type", &mime, "--no-newline"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !data.status.success() || data.stdout.is_empty() {
        return None;
    }
    let mime_type = mime
        .split(';')
        .next()
        .unwrap_or(&mime)
        .trim()
        .to_ascii_lowercase();
    Some(ClipboardPaste::Image {
        bytes: data.stdout,
        mime_type,
    })
}

fn clipboard_image_xclip() -> Option<ClipboardPaste> {
    let targets = std::process::Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !targets.status.success() {
        return None;
    }
    let mime = parse_mime_list_output(&String::from_utf8_lossy(&targets.stdout))?;
    let data = std::process::Command::new("xclip")
        .args(["-selection", "clipboard", "-t", &mime, "-o"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !data.status.success() || data.stdout.is_empty() {
        return None;
    }
    let mime_type = mime
        .split(';')
        .next()
        .unwrap_or(&mime)
        .trim()
        .to_ascii_lowercase();
    Some(ClipboardPaste::Image {
        bytes: data.stdout,
        mime_type,
    })
}

fn clipboard_text() -> Option<String> {
    for (command, args) in [
        ("xclip", vec!["-selection", "clipboard", "-o"]),
        ("wl-paste", vec!["--no-newline"]),
    ] {
        if let Ok(output) = std::process::Command::new(command)
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            && output.status.success()
            && !output.stdout.is_empty()
        {
            return Some(String::from_utf8_lossy(&output.stdout).into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_fixture(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([255, 0, 0, 255]),
        ));
        encode_png(&image).unwrap()
    }

    fn patterned_rgba(alpha: u8) -> DynamicImage {
        let mut state = 1_u32;
        DynamicImage::ImageRgba8(image::RgbaImage::from_fn(64, 64, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [red, green, blue, _] = state.to_be_bytes();
            image::Rgba([red, green, blue, alpha])
        }))
    }

    #[test]
    fn clipboard_files_are_private_and_use_the_detected_format() {
        let bytes = png_fixture(2, 2);
        let path = save_clipboard_image(&bytes, "image/jpeg").unwrap();
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn image_byte_counts_exclude_base64_padding() {
        for size in [1, 2, 3, 1024, 2048] {
            let block = ImageBlock::new("image/png", BASE64.encode(vec![1; size]));
            assert_eq!(block.expected_bytes(), size);
        }
    }

    #[test]
    fn detects_supported_image_signatures() {
        assert_eq!(detect_mime(&png_fixture(1, 1)), Some("image/png"));
        assert_eq!(detect_mime(b"GIF89a...."), Some("image/gif"));
        assert_eq!(detect_mime(b"RIFF1234WEBP"), Some("image/webp"));
        assert_eq!(detect_mime(b"not an image"), None);
    }

    #[test]
    fn keeps_small_images_and_encodes_base64() {
        let bytes = png_fixture(4, 4);
        let processed = process_image(&bytes, "image/png", true, ResizeOptions::default()).unwrap();
        assert_eq!(processed.mime_type, "image/png");
        assert!(!processed.was_resized);
        assert_eq!(BASE64.decode(&processed.data).unwrap(), bytes);
    }

    #[test]
    fn fitting_both_limits_does_not_round_twice() {
        let options = ResizeOptions {
            max_width: 5,
            max_height: 4,
            ..ResizeOptions::default()
        };
        let processed = process_image(&png_fixture(6, 10), "image/png", true, options).unwrap();
        assert_eq!((processed.width, processed.height), (2, 4));
    }

    #[test]
    fn clipboard_prefers_convertible_bmp_over_unsupported_images() {
        assert_eq!(
            parse_mime_list_output("image/svg+xml\nimage/bmp").as_deref(),
            Some("image/bmp")
        );
    }

    #[test]
    fn resizes_images_over_the_dimension_limit() {
        let bytes = png_fixture(16, 8);
        let options = ResizeOptions {
            max_width: 8,
            max_height: 8,
            ..ResizeOptions::default()
        };
        let processed = process_image(&bytes, "image/png", true, options).unwrap();
        assert!(processed.was_resized);
        assert!(processed.width <= 8);
        assert!(processed.height <= 8);
        assert_eq!(
            (processed.original_width, processed.original_height),
            (16, 8)
        );
        assert!(
            processed
                .hints_with_dimensions()
                .iter()
                .any(|hint| hint.contains("original 16x8"))
        );
    }

    #[test]
    fn resize_hints_account_for_rounding_on_each_axis() {
        let bytes = png_fixture(1, 10);
        let options = ResizeOptions {
            max_height: 2,
            ..ResizeOptions::default()
        };
        let processed = process_image(&bytes, "image/png", true, options).unwrap();
        assert!(
            processed.hints_with_dimensions()[0].contains("Multiply x by 1.0000 and y by 5.0000")
        );
    }

    #[test]
    fn zero_dimension_limits_cannot_fit_an_image() {
        let bytes = png_fixture(2, 2);
        for (max_width, max_height) in [(0, 1), (1, 0)] {
            let options = ResizeOptions {
                max_width,
                max_height,
                ..ResizeOptions::default()
            };
            assert!(matches!(
                process_image(&bytes, "image/png", true, options),
                Err(ProcessImageError::TooLarge)
            ));
        }
    }

    #[test]
    fn prefers_lossless_png_even_when_jpeg_is_smaller() {
        let image = patterned_rgba(255);
        let bytes = encode_png(&image).unwrap();
        let resized = image.resize_exact(48, 48, FilterType::Lanczos3);
        let png = encode_png(&resized).unwrap();
        let jpeg = encode_jpeg(&resized.to_rgb8(), 80).unwrap();
        assert!(bytes_base64_size(jpeg.len()) < bytes_base64_size(png.len()));
        let options = ResizeOptions {
            max_width: 48,
            max_height: 48,
            max_bytes: bytes_base64_size(png.len()) + 1,
            ..ResizeOptions::default()
        };

        let processed = process_image(&bytes, "image/png", true, options).unwrap();
        assert_eq!(processed.mime_type, "image/png");
        assert_eq!(BASE64.decode(&processed.data).unwrap(), png);
    }

    #[test]
    fn tries_jpeg_in_descending_order_without_exceeding_configured_quality() {
        let image = patterned_rgba(255);
        let png = encode_png(&image).unwrap();
        let rgb = image.to_rgb8();
        let jpeg_85 = encode_jpeg(&rgb, 85).unwrap();
        let jpeg_80 = encode_jpeg(&rgb, 80).unwrap();
        let jpeg_70 = encode_jpeg(&rgb, 70).unwrap();
        let jpeg_40 = encode_jpeg(&rgb, 40).unwrap();
        let generous_limit = bytes_base64_size(jpeg_85.len()) + 1;
        let tight_limit = bytes_base64_size(jpeg_80.len());
        assert!(generous_limit < bytes_base64_size(png.len()));
        assert!(tight_limit < generous_limit);
        assert!(bytes_base64_size(jpeg_70.len()) < tight_limit);
        assert!(bytes_base64_size(jpeg_40.len()) < bytes_base64_size(jpeg_70.len()));

        for (max_bytes, expected) in [(generous_limit, jpeg_80), (tight_limit, jpeg_70)] {
            let options = ResizeOptions {
                max_bytes,
                ..ResizeOptions::default()
            };
            let processed = process_image(&png, "image/png", true, options).unwrap();
            assert_eq!(processed.mime_type, "image/jpeg");
            assert!(processed.was_resized);
            assert_eq!((processed.width, processed.height), (64, 64));
            assert!(processed.hints_with_dimensions().is_empty());
            assert_eq!(BASE64.decode(&processed.data).unwrap(), expected);
        }
    }

    #[test]
    fn shrinks_transparent_images_instead_of_falling_back_to_jpeg() {
        let image = patterned_rgba(100);
        let png = encode_png(&image).unwrap();
        let jpeg = encode_jpeg(&image.to_rgb8(), 80).unwrap();
        let max_bytes = bytes_base64_size(jpeg.len()) + 1;
        assert!(max_bytes < bytes_base64_size(png.len()));
        let options = ResizeOptions {
            max_bytes,
            ..ResizeOptions::default()
        };

        let processed = process_image(&png, "image/png", true, options).unwrap();
        assert_eq!(processed.mime_type, "image/png");
        assert!(processed.was_resized);
        assert!(processed.width < 64);
        assert!(processed.data.len() < max_bytes);
        let decoded = decode(&BASE64.decode(&processed.data).unwrap()).unwrap();
        assert!(
            decoded
                .as_rgba8()
                .unwrap()
                .pixels()
                .all(|pixel| pixel[3] == 100)
        );
    }

    #[test]
    fn rejects_undecodable_images_with_or_without_resizing() {
        for auto_resize in [false, true] {
            assert!(matches!(
                process_image(
                    b"not a PNG",
                    "image/png",
                    auto_resize,
                    ResizeOptions::default()
                ),
                Err(ProcessImageError::Undecodable)
            ));
            assert!(matches!(
                process_image(b"not a BMP", "image/bmp", auto_resize, ResizeOptions::default()),
                Err(ProcessImageError::Unsupported(mime)) if mime == "image/bmp"
            ));
        }
    }

    #[test]
    fn converts_bmp_to_png_with_or_without_resizing_enabled() {
        let image = patterned_rgba(255);
        let mut bmp = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bmp), ImageFormat::Bmp)
            .unwrap();
        for auto_resize in [false, true] {
            let processed =
                process_image(&bmp, "image/bmp", auto_resize, ResizeOptions::default()).unwrap();
            assert_eq!(processed.mime_type, "image/png");
            assert_eq!(processed.converted_from.as_deref(), Some("image/bmp"));
            assert_eq!((processed.width, processed.height), (64, 64));
            assert!(!processed.was_resized);
            let png = BASE64.decode(&processed.data).unwrap();
            assert_eq!(detect_mime(&png), Some("image/png"));
            assert_eq!(decode(&png).unwrap().to_rgba8(), image.to_rgba8());
        }
    }

    #[test]
    fn explicit_image_mentions_can_start_with_a_dash() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("-shot.png"), png_fixture(2, 2)).unwrap();
        assert!(
            extract_prompt_images("-shot.png", directory.path())
                .images
                .is_empty()
        );
        assert_eq!(
            extract_prompt_images("@-shot.png", directory.path())
                .images
                .len(),
            1
        );
    }

    #[test]
    fn prose_does_not_swallow_quoted_image_mentions() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("it's #1.png"), png_fixture(2, 2)).unwrap();
        for prompt in [
            r#"What's in @"it's #1.png" here?"#,
            r#"# Compare @"it's #1.png""#,
            r#"Don't ignore @"it's #1.png" if it's small"#,
        ] {
            assert_eq!(
                extract_prompt_images(prompt, directory.path()).images.len(),
                1
            );
        }
    }

    #[test]
    fn extracts_at_image_references_and_ignores_text_files() {
        let directory = tempfile::tempdir().unwrap();
        let image_path = directory.path().join("shot.png");
        std::fs::write(&image_path, png_fixture(2, 2)).unwrap();
        std::fs::write(directory.path().join("note.txt"), "hello").unwrap();
        let found = extract_prompt_images("@shot.png @note.txt please look", directory.path());
        assert_eq!(found.images.len(), 1);
        assert_eq!(found.images[0].mime_type, "image/png");
    }

    #[test]
    fn normalizes_modalities() {
        assert_eq!(
            normalize_input_modalities(&["text".into(), "image/png".into()]),
            ["text", "image"]
        );
        assert_eq!(normalize_input_modalities(&["text".into()]), ["text"]);
    }
}
