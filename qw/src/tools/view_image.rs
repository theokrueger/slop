//! The view_image tool.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::Deserialize;
use serde_json::json;

use super::{Tool, ToolEnvironment, ToolResult};
use crate::images::{self, ResizeOptions};
use crate::providers::ToolCall;

#[derive(Debug)]
pub struct ViewImage;

impl Tool for ViewImage {
    fn name(&self) -> &'static str {
        "view_image"
    }

    fn description(&self) -> &'static str {
        "read an image file and attach it to the conversation as an image content block. supports png, jpeg, gif, webp, and bmp."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "image file path, relative or absolute"
                }
            },
            "required": ["path"]
        })
    }

    fn execute(
        &self,
        call: &ToolCall,
        environment: &ToolEnvironment<'_>,
        _cancelled: Option<&AtomicBool>,
        _on_output: Option<&mut dyn FnMut(&str)>,
    ) -> ToolResult {
        view_image(call, environment)
    }
}

#[derive(Deserialize)]
struct Arguments {
    #[serde(alias = "file_path", alias = "filepath")]
    path: String,
}

fn view_image(call: &ToolCall, environment: &ToolEnvironment<'_>) -> ToolResult {
    let arguments: Arguments = match serde_json::from_str(&call.arguments) {
        Ok(arguments) => arguments,
        Err(error) => return failure(format!("view_image: invalid arguments: {error}")),
    };
    let raw_path = arguments.path.trim();
    if raw_path.is_empty() {
        return failure("view_image: path must not be empty");
    }
    let path = resolve_path(raw_path, environment.cwd);
    // Opening a FIFO for MIME detection can block indefinitely without a writer.
    if !path.is_file() {
        return failure(format!(
            "view_image: not a regular file: {}",
            path.display()
        ));
    }
    let processed = match images::process_file(&path, true, ResizeOptions::default()) {
        Ok(processed) => processed,
        Err(error) => return failure(format!("view_image: {error}")),
    };
    let mut output_lines = vec![format!("Image: {}x{}", processed.width, processed.height)];
    output_lines.extend(processed.hints_with_dimensions());
    ToolResult {
        output: output_lines.join("\n"),
        images: vec![processed.block()],
        is_error: false,
    }
}

fn resolve_path(raw: &str, cwd: &Path) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        return directories::BaseDirs::new()
            .map(|dirs| dirs.home_dir().join(rest))
            .unwrap_or_else(|| PathBuf::from(raw));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn failure(message: impl Into<String>) -> ToolResult {
    ToolResult {
        output: message.into(),
        images: Vec::new(),
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

    use super::*;

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut image = RgbImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            let shade = ((x * 255 / width.max(1)) + (y * 255 / height.max(1))).min(255) as u8;
            *pixel = Rgb([shade, 255 - shade, 128]);
        }
        let mut bytes = Vec::new();
        DynamicImage::ImageRgb8(image)
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .unwrap();
        bytes
    }

    fn environment(cwd: &Path) -> ToolEnvironment<'_> {
        ToolEnvironment {
            cwd,
            data_dir: cwd,
            config_dir: cwd,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        }
    }

    fn call(arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: "view_image".into(),
            arguments: arguments.to_string(),
        }
    }

    #[test]
    fn returns_the_image_block_for_model_vision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shot.png");
        std::fs::write(&path, png_bytes(12, 8)).unwrap();
        let result = ViewImage.execute(
            &call(json!({"path": "shot.png"})),
            &environment(directory.path()),
            None,
            None,
        );
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0].mime_type, "image/png");
        assert!(result.output.contains("12x8"), "{}", result.output);
    }

    #[test]
    fn rejects_non_regular_files_before_image_detection() {
        let directory = tempfile::tempdir().unwrap();
        let result = ViewImage.execute(
            &call(json!({"path": "."})),
            &environment(directory.path()),
            None,
            None,
        );
        assert!(result.is_error);
        assert!(result.output.contains("not a regular file"));
    }

    #[test]
    fn reports_missing_and_non_image_files_as_errors() {
        let directory = tempfile::tempdir().unwrap();
        let result = ViewImage.execute(
            &call(json!({"path": "missing.png"})),
            &environment(directory.path()),
            None,
            None,
        );
        assert!(result.is_error);
        assert!(result.images.is_empty());

        std::fs::write(directory.path().join("note.txt"), "hello").unwrap();
        let result = ViewImage.execute(
            &call(json!({"path": "note.txt"})),
            &environment(directory.path()),
            None,
            None,
        );
        assert!(result.is_error);
        assert!(result.output.contains("not a supported image file"));
    }

    #[test]
    fn rejects_empty_or_invalid_arguments() {
        let directory = tempfile::tempdir().unwrap();
        let empty = ViewImage.execute(
            &call(json!({"path": ""})),
            &environment(directory.path()),
            None,
            None,
        );
        assert!(empty.is_error);
        let invalid =
            ViewImage.execute(&call(json!({})), &environment(directory.path()), None, None);
        assert!(invalid.is_error);
        assert!(invalid.output.contains("invalid arguments"));
    }
}
