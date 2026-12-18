//! Shared bounded command output capture.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

const MAX_LINES: usize = 2_000;
const MAX_BYTES: usize = 50 * 1024;
static OUTPUT_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Incrementally tracks streaming output with bounded memory, keeping a
/// decoded tail for display and streaming the full output to a file when it
/// outgrows the display limits.
pub(crate) struct OutputAccumulator {
    max_lines: usize,
    max_bytes: usize,
    max_rolling_bytes: usize,
    data_dir: PathBuf,
    decoder: Utf8Decoder,
    raw_chunks: Vec<Vec<u8>>,
    tail_text: String,
    tail_bytes: usize,
    tail_starts_at_line_boundary: bool,
    total_raw_bytes: usize,
    total_decoded_bytes: usize,
    completed_lines: usize,
    total_lines: usize,
    current_line_bytes: usize,
    has_open_line: bool,
    finished: bool,
    temp_file: Option<TempOutputFile>,
    temp_file_error: Option<String>,
    temp_file_attempted: bool,
}

impl OutputAccumulator {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            max_lines: MAX_LINES,
            max_bytes: MAX_BYTES,
            max_rolling_bytes: MAX_BYTES * 2,
            data_dir: data_dir.to_owned(),
            decoder: Utf8Decoder::default(),
            raw_chunks: Vec::new(),
            tail_text: String::new(),
            tail_bytes: 0,
            tail_starts_at_line_boundary: true,
            total_raw_bytes: 0,
            total_decoded_bytes: 0,
            completed_lines: 0,
            total_lines: 0,
            current_line_bytes: 0,
            has_open_line: false,
            finished: false,
            temp_file: None,
            temp_file_error: None,
            temp_file_attempted: false,
        }
    }

    pub(crate) fn append(&mut self, data: &[u8]) -> String {
        if self.finished {
            return String::new();
        }
        self.total_raw_bytes += data.len();
        let text = self.decoder.decode(data);
        self.append_decoded_text(&text);
        if self.temp_file.is_some() || self.temp_file_attempted || self.should_use_temp_file() {
            self.ensure_temp_file();
            if let Some(file) = &mut self.temp_file {
                file.write(data);
            }
        } else if !data.is_empty() {
            self.raw_chunks.push(data.to_vec());
        }
        text
    }

    pub(crate) fn finish(&mut self) -> String {
        if self.finished {
            return String::new();
        }
        self.finished = true;
        let text = self.decoder.finish();
        self.append_decoded_text(&text);
        if self.should_use_temp_file() {
            self.ensure_temp_file();
        }
        text
    }

    pub(crate) fn close_temp_file(&mut self) {
        if let Some(file) = &mut self.temp_file {
            file.close();
        }
    }

    pub(crate) fn full_output_path(&self) -> Option<PathBuf> {
        match &self.temp_file {
            Some(file) if file.error.is_none() => Some(file.path.clone()),
            _ => None,
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let retained = self.retained_text();
        let mut truncation = truncate_tail(&retained, self.max_lines, self.max_bytes);
        let truncated =
            self.total_lines > self.max_lines || self.total_decoded_bytes > self.max_bytes;
        truncation.truncated = truncated;
        truncation.truncated_by = if truncated {
            truncation
                .truncated_by
                .or(Some(if self.total_decoded_bytes > self.max_bytes {
                    TruncatedBy::Bytes
                } else {
                    TruncatedBy::Lines
                }))
        } else {
            None
        };
        truncation.total_lines = self.total_lines;
        truncation.total_bytes = self.total_decoded_bytes;
        let full_output_file = match &self.temp_file {
            Some(file) => Some(file.result()),
            None => self.temp_file_error.clone().map(OutputFile::Failed),
        };
        Snapshot {
            content: truncation.content.clone(),
            truncation,
            full_output_file,
            last_line_bytes: self.current_line_bytes,
        }
    }

    fn append_decoded_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bytes = text.len();
        self.total_decoded_bytes += bytes;
        self.tail_text.push_str(text);
        self.tail_bytes += bytes;
        if self.tail_bytes > self.max_rolling_bytes * 2 {
            self.trim_tail();
        }

        let mut newlines = 0usize;
        let mut last_newline = None;
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                newlines += 1;
                last_newline = Some(index);
            }
        }
        let tail = match last_newline {
            Some(index) => &text[index + 1..],
            None => text,
        };
        if newlines == 0 {
            self.current_line_bytes += bytes;
            self.has_open_line = true;
        } else {
            self.completed_lines += newlines;
            self.current_line_bytes = tail.len();
            self.has_open_line = !tail.is_empty();
        }
        self.total_lines = self.completed_lines + usize::from(self.has_open_line);
    }

    fn trim_tail(&mut self) {
        let bytes = self.tail_text.as_bytes();
        if bytes.len() <= self.max_rolling_bytes {
            self.tail_bytes = bytes.len();
            return;
        }
        let mut start = bytes.len() - self.max_rolling_bytes;
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
        }
        if start > 0 {
            self.tail_starts_at_line_boundary = bytes[start - 1] == b'\n';
        }
        self.tail_text = String::from_utf8_lossy(&bytes[start..]).into_owned();
        self.tail_bytes = self.tail_text.len();
    }

    /// Clipping drops the partial first line of the tail. When the tail is only
    /// the end of one over-long line (plus blank lines), nothing is left, so it
    /// keeps the end of that line instead.
    fn retained_text(&self) -> String {
        let clipped = self.snapshot_text();
        if clipped.trim().is_empty() {
            self.tail_text.clone()
        } else {
            clipped
        }
    }

    fn snapshot_text(&self) -> String {
        if self.tail_starts_at_line_boundary {
            return self.tail_text.clone();
        }
        match self.tail_text.find('\n') {
            Some(index) => self.tail_text[index + 1..].to_owned(),
            None => self.tail_text.clone(),
        }
    }

    fn should_use_temp_file(&self) -> bool {
        self.total_raw_bytes > self.max_bytes
            || self.total_decoded_bytes > self.max_bytes
            || self.total_lines > self.max_lines
    }

    fn ensure_temp_file(&mut self) {
        if self.temp_file_attempted {
            return;
        }
        self.temp_file_attempted = true;
        match TempOutputFile::create(&self.data_dir) {
            Ok(mut file) => {
                for chunk in &self.raw_chunks {
                    file.write(chunk);
                }
                self.raw_chunks.clear();
                self.temp_file = Some(file);
            }
            Err(error) => {
                self.raw_chunks.clear();
                self.temp_file_error = Some(error.to_string());
            }
        }
    }
}

/// Streaming UTF-8 decoder: holds back an incomplete trailing sequence until
/// the next chunk, and replaces invalid bytes like Node's `TextDecoder`.
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn decode(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let mut text = String::new();
        let mut index = 0;
        loop {
            if index >= self.pending.len() {
                break;
            }
            match std::str::from_utf8(&self.pending[index..]) {
                Ok(valid) => {
                    text.push_str(valid);
                    index = self.pending.len();
                    break;
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) =
                            std::str::from_utf8(&self.pending[index..index + valid_up_to])
                        {
                            text.push_str(valid);
                        }
                        index += valid_up_to;
                    }
                    match error.error_len() {
                        Some(invalid) => {
                            text.push('\u{FFFD}');
                            index += invalid;
                        }
                        None => break,
                    }
                }
            }
        }
        if index > 0 {
            self.pending.drain(..index);
        }
        text
    }

    pub(crate) fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

pub(crate) enum OutputFile {
    Saved(PathBuf),
    Failed(String),
}

struct TempOutputFile {
    path: PathBuf,
    file: Option<File>,
    error: Option<String>,
}

impl TempOutputFile {
    fn create(data_dir: &Path) -> Result<Self> {
        let (path, file) = create_output_file(data_dir)?;
        Ok(Self {
            path,
            file: Some(file),
            error: None,
        })
    }

    fn write(&mut self, data: &[u8]) {
        if self.error.is_some() {
            return;
        }
        if let Some(file) = &mut self.file
            && let Err(error) = file.write_all(data)
        {
            self.fail(error.to_string());
        }
    }

    fn fail(&mut self, error: String) {
        self.file.take();
        let _ = std::fs::remove_file(&self.path);
        self.error = Some(error);
    }

    fn close(&mut self) {
        if let Some(mut file) = self.file.take()
            && let Err(error) = file.flush()
        {
            self.fail(error.to_string());
        }
    }

    fn result(&self) -> OutputFile {
        match &self.error {
            Some(error) => OutputFile::Failed(error.clone()),
            None => OutputFile::Saved(self.path.clone()),
        }
    }
}

pub(crate) struct Snapshot {
    content: String,
    truncation: Truncation,
    full_output_file: Option<OutputFile>,
    last_line_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TruncatedBy {
    Lines,
    Bytes,
}

struct Truncation {
    content: String,
    truncated: bool,
    truncated_by: Option<TruncatedBy>,
    total_lines: usize,
    total_bytes: usize,
    output_lines: usize,
    output_bytes: usize,
    last_line_partial: bool,
}

fn split_lines_for_counting(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn is_blank_line(line: &str) -> bool {
    line.trim().is_empty()
}

/// Keep the last `max_lines` lines / `max_bytes` bytes, whichever is hit
/// first, including the over-long last line edge case that keeps the end of
/// the line instead of only blank lines.
fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Truncation {
            content: content.to_owned(),
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            last_line_partial: false,
        };
    }

    let mut kept: Vec<String> = Vec::new();
    let mut output_bytes = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;

    for line in lines.iter().rev() {
        if kept.len() >= max_lines {
            break;
        }
        let line_bytes = line.len() + usize::from(!kept.is_empty());
        if output_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            let remaining = max_bytes
                .saturating_sub(output_bytes)
                .saturating_sub(usize::from(!kept.is_empty()));
            if kept.is_empty()
                || (!is_blank_line(line)
                    && kept.iter().all(|line| is_blank_line(line))
                    && remaining > 0)
            {
                let truncated_line = truncate_string_to_bytes_from_end(line, remaining);
                output_bytes += line_bytes - line.len() + truncated_line.len();
                kept.insert(0, truncated_line);
                last_line_partial = true;
            }
            break;
        }
        kept.insert(0, (*line).to_owned());
        output_bytes += line_bytes;
    }

    if kept.len() >= max_lines && output_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    let output_content = kept.join("\n");
    let final_output_bytes = output_content.len();
    Truncation {
        content: output_content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: kept.len(),
        output_bytes: final_output_bytes,
        last_line_partial,
    }
}

fn truncate_string_to_bytes_from_end(text: &str, max_bytes: usize) -> String {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = bytes.len() - max_bytes;
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn format_output(snapshot: &Snapshot, empty_text: &str) -> String {
    let truncation = &snapshot.truncation;
    let content = snapshot.content.trim_end_matches(['\n', '\r']);
    let mut text = if content.is_empty() {
        empty_text.to_owned()
    } else {
        content.to_owned()
    };
    if !truncation.truncated {
        return text;
    }

    let full_output = match &snapshot.full_output_file {
        Some(OutputFile::Saved(path)) => format!("Full output: {}", path.display()),
        Some(OutputFile::Failed(error)) => format!("Could not save the full output: {error}"),
        None => "Full output: unavailable".to_owned(),
    };
    let start_line = truncation.total_lines - truncation.output_lines + 1;
    let end_line = truncation.total_lines;
    if truncation.last_line_partial {
        text.push_str(&format!(
            "\n\n[Showing last {} of line {} (line is {}). {}]",
            format_size(truncation.output_bytes),
            start_line,
            format_size(snapshot.last_line_bytes),
            full_output
        ));
    } else if truncation.truncated_by == Some(TruncatedBy::Lines) {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {}. {full_output}]",
            truncation.total_lines
        ));
    } else {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). {full_output}]",
            truncation.total_lines,
            format_size(MAX_BYTES)
        ));
    }
    text
}

pub(crate) fn create_output_file(data_dir: &Path) -> Result<(PathBuf, File)> {
    let directory = data_dir.join("tool-output");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let process_id = std::process::id();

    for _ in 0..100 {
        let unique_id = OUTPUT_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!("{timestamp}-{process_id}-{unique_id}-bash.log"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("failed to create {}", path.display()));
            }
        }
    }

    bail!(
        "failed to create a unique output file in {}",
        directory.display()
    )
}
