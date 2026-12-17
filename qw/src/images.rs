//! Image attachments: detection, normalization, resizing, and helpers for
//! model content blocks.

use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use serde::{Deserialize, Serialize};

pub const SUPPORTED_MIME_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
];
const INLINE_MIME_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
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
        self.data.len() * 3 / 4
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ResizeOptions {
    pub max_width: u32,
    pub max_height: u32,
    /// Maximum base64-encoded payload size.
    pub max_bytes: usize,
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

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut cursor = Cursor::new(&mut bytes);
        let mut encoder = JpegEncoder::new_with_quality(&mut cursor, quality);
        encoder.encode_image(image).ok()?;
    }
    Some(bytes)
}

fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    image::load_from_memory(bytes).ok()
}

/// Convert unsupported-but-decodable image bytes to PNG.
fn convert_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    encode_png(&decode(bytes)?)
}

pub fn process_image(
    bytes: &[u8],
    mime_type: &str,
    auto_resize: bool,
    options: ResizeOptions,
) -> Result<ProcessedImage, ProcessImageError> {
    let normalized_mime = normalize_mime(mime_type);
    let (normalized_bytes, normalized_mime, converted_from) = match normalized_mime {
        Some(mime) => (bytes.to_vec(), mime.to_owned(), None),
        None => {
            let png = convert_to_png(bytes)
                .ok_or_else(|| ProcessImageError::Unsupported(base_mime(mime_type)))?;
            (png, "image/png".to_owned(), Some(base_mime(mime_type)))
        }
    };

    if !auto_resize {
        let (width, height) = decode(&normalized_bytes)
            .map(|image| (image.width(), image.height()))
            .unwrap_or((0, 0));
        return Ok(ProcessedImage {
            data: BASE64.encode(&normalized_bytes),
            mime_type: normalized_mime,
            hints: conversion_hint(converted_from.as_deref(), None),
            width,
            height,
            original_width: width,
            original_height: height,
            was_resized: false,
            converted_from,
        });
    }

    let Some(image) = decode(&normalized_bytes) else {
        return Err(ProcessImageError::Undecodable);
    };
    let original_width = image.width();
    let original_height = image.height();
    let input_base64_size = bytes_base64_size(normalized_bytes.len());
    if original_width <= options.max_width
        && original_height <= options.max_height
        && input_base64_size < options.max_bytes
    {
        return Ok(ProcessedImage {
            data: BASE64.encode(&normalized_bytes),
            mime_type: normalized_mime.clone(),
            hints: conversion_hint(converted_from.as_deref(), Some(&normalized_mime)),
            width: original_width,
            height: original_height,
            original_width,
            original_height,
            was_resized: false,
            converted_from,
        });
    }

    let mut target_width = original_width;
    let mut target_height = original_height;
    if target_width > options.max_width {
        target_height = ((target_height as f64 * options.max_width as f64) / target_width as f64)
            .round() as u32;
        target_width = options.max_width;
    }
    if target_height > options.max_height {
        target_width = ((target_width as f64 * options.max_height as f64) / target_height as f64)
            .round() as u32;
        target_height = options.max_height;
    }
    target_width = target_width.max(1);
    target_height = target_height.max(1);

    let mut qualities = vec![options.jpeg_quality];
    for quality in [85, 70, 55, 40] {
        if !qualities.contains(&quality) {
            qualities.push(quality);
        }
    }
    let mut current_width = target_width;
    let mut current_height = target_height;
    loop {
        let resized =
            image::imageops::resize(&image, current_width, current_height, FilterType::Lanczos3);
        let dynamic = DynamicImage::ImageRgba8(resized);
        let png = encode_png(&dynamic);
        let jpegs = qualities
            .iter()
            .filter_map(|quality| encode_jpeg(&dynamic, *quality))
            .collect::<Vec<_>>();
        let mut candidates = Vec::new();
        if let Some(png) = png {
            candidates.push(("image/png", png));
        }
        for jpeg in jpegs {
            candidates.push(("image/jpeg", jpeg));
        }
        candidates.sort_by_key(|(_, bytes)| bytes_base64_size(bytes.len()));
        for (candidate_mime, candidate_bytes) in candidates {
            if bytes_base64_size(candidate_bytes.len()) < options.max_bytes {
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
        if self.was_resized && self.width > 0 && self.height > 0 {
            let scale = self.original_width as f64 / self.width as f64;
            hints.push(format!(
                "[Image: original {}x{}, displayed at {}x{}. Multiply coordinates by {:.2} to map to original image.]",
                self.original_width, self.original_height, self.width, self.height, scale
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
    let mut normalized = Vec::with_capacity(images.len());
    for image in images {
        let Ok(bytes) = BASE64.decode(image.data.as_bytes()) else {
            normalized.push(image);
            continue;
        };
        match process_image(
            &bytes,
            &image.mime_type,
            auto_resize,
            ResizeOptions::default(),
        ) {
            Ok(processed) => normalized.push(processed.block()),
            Err(_) => normalized.push(image),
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

/// Extract existing image file references from prompt text. `@path` mentions
/// and bare paths to image files are recognized; processing failures become
/// text hints appended by the caller.
pub struct PromptImages {
    pub images: Vec<ImageBlock>,
    pub hints: Vec<String>,
}

pub fn extract_prompt_images(text: &str, cwd: &Path) -> PromptImages {
    use std::collections::HashSet;
    let mut images = Vec::new();
    let mut hints = Vec::new();
    let mut seen = HashSet::new();
    let tokens = shell_words::split(text).unwrap_or_else(|_| {
        text.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    for token in tokens {
        let path_token = token.strip_prefix('@').unwrap_or(&token);
        if path_token.is_empty() || path_token.starts_with('-') {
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
                for hint in processed.hints_with_dimensions() {
                    hints.push(hint);
                }
                images.push(processed.block());
            }
            Err(error) => hints.push(error.message()),
        }
    }
    PromptImages { images, hints }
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
    for preferred in INLINE_MIME_TYPES {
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
