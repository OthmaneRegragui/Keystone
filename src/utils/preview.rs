//! Preview generation helpers used by the background preview worker.
//!
//! Everything here is read-only with respect to the stored original: images,
//! videos and PDFs are rasterised into a small JPEG thumbnail; text and
//! Word/Excel documents are reduced to a UTF-8 excerpt.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::models::PreviewKind;

/// Maximum number of text characters kept in a text preview.
pub const MAX_TEXT_CHARS: usize = 64 * 1024;
/// Maximum bytes read from a plain-text file before truncation.
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Longest side of generated thumbnails, in pixels.
pub const THUMBNAIL_MAX_DIM: u32 = 512;
/// Upper bound on an Office archive loaded for text extraction.
const MAX_OFFICE_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound on any single XML entry read out of an Office archive.
const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
/// Safety limits for spreadsheet previews.
const MAX_EXCEL_ROWS: usize = 200;
const MAX_EXCEL_COLS: usize = 32;
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);

/// What kind of preview a file should get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewTarget {
    Image,
    Video,
    Pdf,
    Text,
    Word,
    Excel,
}

impl PreviewTarget {
    pub fn kind(self) -> PreviewKind {
        match self {
            Self::Image | Self::Video | Self::Pdf => PreviewKind::Thumbnail,
            Self::Text | Self::Word | Self::Excel => PreviewKind::Text,
        }
    }
}

/// Source bytes for preview generation: either a path on local disk (preferred
/// for large media so it is never buffered in memory) or an in-memory blob.
pub enum PreviewInput<'a> {
    Path(&'a Path),
    Bytes(&'a [u8]),
}

/// Result of a successful generation.
#[derive(Debug, Clone)]
pub struct GeneratedPreview {
    pub kind: PreviewKind,
    pub mime_type: String,
    pub content: Vec<u8>,
}

/// Outcome of a generation attempt.
#[derive(Debug)]
pub enum GenerateError {
    /// The file type or its content cannot be previewed.
    Unsupported(String),
    /// Generation was attempted but failed (tool missing, corrupt file, …).
    Failed(String),
}

impl GenerateError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unsupported(m) | Self::Failed(m) => m,
        }
    }
}

/// Decide which preview a file is eligible for. MIME type wins when specific,
/// otherwise the filename extension is used (uploads often arrive as
/// `application/octet-stream`).
pub fn classify(mime: Option<&str>, filename: &str) -> Option<PreviewTarget> {
    let mime = mime
        .map(|m| m.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    let ext = extension_of(filename);

    // Explicitly active/unsupported image formats are never rasterised by the
    // server; the modal falls back to the raw download for them.
    if mime == "image/svg+xml" || ext == "svg" {
        return None;
    }
    if mime.starts_with("image/") || is_image_ext(&ext) {
        return Some(PreviewTarget::Image);
    }
    if mime.starts_with("video/") || is_video_ext(&ext) {
        return Some(PreviewTarget::Video);
    }
    if mime == "application/pdf" || ext == "pdf" {
        return Some(PreviewTarget::Pdf);
    }

    // Word
    if mime == "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        || mime == "application/msword"
        || ext == "docx"
    {
        return Some(PreviewTarget::Word);
    }
    // Excel
    if mime == "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        || mime == "application/vnd.ms-excel"
        || matches!(ext.as_str(), "xlsx" | "xlsm" | "xls")
    {
        return Some(PreviewTarget::Excel);
    }
    // Plain text / code / markup
    if mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/x-sh"
        )
        || is_text_ext(&ext)
    {
        return Some(PreviewTarget::Text);
    }

    None
}

fn extension_of(filename: &str) -> String {
    match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && !ext.contains('/') => {
            ext.to_ascii_lowercase()
        }
        _ => String::new(),
    }
}

fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "jpe" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "avif"
    )
}

fn is_video_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4" | "m4v" | "webm" | "mov" | "mkv" | "avi" | "mpg" | "mpeg" | "wmv" | "3gp" | "ts"
    )
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "md"
            | "markdown"
            | "log"
            | "csv"
            | "tsv"
            | "json"
            | "xml"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "html"
            | "htm"
            | "css"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "rs"
            | "py"
            | "java"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "go"
            | "rb"
            | "php"
            | "sh"
            | "sql"
            | "env"
            | "gitignore"
    )
}

/// Produce a preview for `target` from `input`.
pub async fn generate(
    input: &PreviewInput<'_>,
    target: PreviewTarget,
    filename: &str,
) -> Result<GeneratedPreview, GenerateError> {
    match target {
        PreviewTarget::Image | PreviewTarget::Video | PreviewTarget::Pdf => {
            let bytes = generate_thumbnail(input, target, filename)
                .await
                .map_err(GenerateError::Failed)?;
            Ok(GeneratedPreview {
                kind: PreviewKind::Thumbnail,
                mime_type: "image/jpeg".to_string(),
                content: bytes,
            })
        }
        PreviewTarget::Text => {
            let bytes = read_text_bytes(input, MAX_TEXT_BYTES)
                .map_err(GenerateError::Failed)?;
            let decoded = decode_text(&bytes);
            let text = normalize_text(&decoded, MAX_TEXT_CHARS);
            Ok(GeneratedPreview {
                kind: PreviewKind::Text,
                mime_type: "text/plain".to_string(),
                content: text.into_bytes(),
            })
        }
        PreviewTarget::Word => {
            let bytes = read_whole(input, MAX_OFFICE_BYTES).map_err(GenerateError::Failed)?;
            let raw = extract_docx_text(&bytes).map_err(GenerateError::Unsupported)?;
            Ok(GeneratedPreview {
                kind: PreviewKind::Text,
                mime_type: "text/plain".to_string(),
                content: raw.into_bytes(),
            })
        }
        PreviewTarget::Excel => {
            let bytes = read_whole(input, MAX_OFFICE_BYTES).map_err(GenerateError::Failed)?;
            let raw = extract_xlsx_text(&bytes).map_err(GenerateError::Unsupported)?;
            Ok(GeneratedPreview {
                kind: PreviewKind::Text,
                mime_type: "text/plain".to_string(),
                content: raw.into_bytes(),
            })
        }
    }
}

// ── Thumbnail generation ────────────────────────────────────────────────────

async fn generate_thumbnail(
    input: &PreviewInput<'_>,
    target: PreviewTarget,
    filename: &str,
) -> Result<Vec<u8>, String> {
    // Hold the temp file (when bytes were supplied) for the lifetime of the
    // tool invocation so ffmpeg/pdftoppm can read it from disk.
    let tmp_input;
    let input_path: &Path = match input {
        PreviewInput::Path(path) => path,
        PreviewInput::Bytes(bytes) => {
            let ext = extension_of(filename);
            let suffix = if ext.is_empty() {
                String::new()
            } else {
                format!(".{ext}")
            };
            let mut file = tempfile::Builder::new()
                .prefix("keystone-preview-")
                .suffix(&suffix)
                .tempfile()
                .map_err(|e| format!("failed to create temp file: {e}"))?;
            file.write_all(bytes)
                .map_err(|e| format!("failed to write temp file: {e}"))?;
            file.flush()
                .map_err(|e| format!("failed to flush temp file: {e}"))?;
            tmp_input = file;
            tmp_input.path()
        }
    };

    let out_dir = tempfile::Builder::new()
        .prefix("keystone-thumb-")
        .tempdir()
        .map_err(|e| format!("failed to create output dir: {e}"))?;
    let out_path = out_dir.path().join("thumb.jpg");

    match target {
        PreviewTarget::Pdf => {
            pdftoppm_thumbnail(input_path, out_dir.path()).await?;
        }
        PreviewTarget::Video => {
            // Prefer a frame one second in (avoids black intro frames), then
            // fall back to the first frame for clips shorter than that.
            if ffmpeg_thumbnail(input_path, &out_path, Some("1")).await.is_err()
                || !file_has_bytes(&out_path).await
            {
                ffmpeg_thumbnail(input_path, &out_path, None).await?;
            }
        }
        PreviewTarget::Image => {
            ffmpeg_thumbnail(input_path, &out_path, None).await?;
        }
        _ => return Err("not a thumbnail target".to_string()),
    }

    let bytes = tokio::fs::read(&out_path)
        .await
        .map_err(|e| format!("thumbnail output missing: {e}"))?;
    if bytes.is_empty() {
        return Err("thumbnail output was empty".to_string());
    }
    Ok(bytes)
}

async fn file_has_bytes(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.len() > 0)
        .unwrap_or(false)
}

async fn ffmpeg_thumbnail(
    input: &Path,
    output: &Path,
    seek_sec: Option<&str>,
) -> Result<(), String> {
    let scale = format!(
        "scale='min({0},iw)':'min({0},ih)':force_original_aspect_ratio=decrease",
        THUMBNAIL_MAX_DIM
    );
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y").arg("-loglevel").arg("error");
    if let Some(seek) = seek_sec {
        cmd.arg("-ss").arg(seek);
    }
    cmd.arg("-i")
        .arg(input)
        .arg("-frames:v")
        .arg("1")
        .arg("-vf")
        .arg(&scale)
        .arg("-q:v")
        .arg("4")
        .arg(output);
    run_tool(cmd).await
}

async fn pdftoppm_thumbnail(input: &Path, out_dir: &Path) -> Result<(), String> {
    let prefix = out_dir.join("thumb");
    let mut cmd = Command::new("pdftoppm");
    cmd.arg("-f")
        .arg("1")
        .arg("-l")
        .arg("1")
        .arg("-singlefile")
        .arg("-jpeg")
        .arg("-scale-to")
        .arg(THUMBNAIL_MAX_DIM.to_string())
        .arg(input)
        .arg(&prefix);
    run_tool(cmd).await
}

/// Run an external media tool with a hard timeout and bounded stderr capture.
async fn run_tool(mut cmd: Command) -> Result<(), String> {
    let program = cmd.as_std().get_program().to_string_lossy().to_string();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    match tokio::time::timeout(TOOL_TIMEOUT, cmd.output()).await {
        Err(_) => Err(format!("{program} timed out")),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("{program} is not installed"))
        }
        Ok(Err(e)) => Err(format!("{program} failed to start: {e}")),
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let msg: String = stderr.trim().chars().take(400).collect();
            if msg.is_empty() {
                Err(format!("{program} exited with {}", out.status))
            } else {
                Err(format!("{program} exited with {}: {msg}", out.status))
            }
        }
    }
}

// ── Text helpers ────────────────────────────────────────────────────────────

fn read_whole(input: &PreviewInput<'_>, limit: usize) -> Result<Vec<u8>, String> {
    match input {
        PreviewInput::Bytes(bytes) => {
            if bytes.len() > limit {
                Err("file too large to preview".to_string())
            } else {
                Ok(bytes.to_vec())
            }
        }
        PreviewInput::Path(path) => {
            let meta = std::fs::metadata(path).map_err(|e| format!("failed to stat file: {e}"))?;
            if meta.len() > limit as u64 {
                return Err("file too large to preview".to_string());
            }
            std::fs::read(path).map_err(|e| format!("failed to read file: {e}"))
        }
    }
}

fn read_text_bytes(input: &PreviewInput<'_>, limit: usize) -> Result<Vec<u8>, String> {
    match input {
        PreviewInput::Bytes(bytes) => Ok(bytes[..bytes.len().min(limit)].to_vec()),
        PreviewInput::Path(path) => {
            let file = std::fs::File::open(path).map_err(|e| format!("failed to open file: {e}"))?;
            let mut buf = Vec::new();
            file.take(limit as u64)
                .read_to_end(&mut buf)
                .map_err(|e| format!("failed to read file: {e}"))?;
            Ok(buf)
        }
    }
}

/// Decode bytes that may be UTF-8, UTF-16LE/BE (with BOM), or arbitrary
/// binary (lossy). Binary control characters are stripped later.
fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Normalize line endings, strip control characters, collapse long runs of
/// blank lines, and cap the excerpt at `max_chars` characters.
pub fn normalize_text(raw: &str, max_chars: usize) -> String {
    let raw = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::new();
    let mut chars = 0usize;
    let mut newline_run = 0usize;
    let mut truncated = false;

    for ch in raw.chars() {
        let ch = match ch {
            '\n' => {
                newline_run += 1;
                if newline_run > 2 {
                    continue;
                }
                '\n'
            }
            '\t' => '\t',
            c if c.is_control() => continue,
            c => {
                newline_run = 0;
                c
            }
        };
        if chars >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        chars += 1;
    }
    if truncated {
        out.push_str("\n…");
    }
    out.trim_end().to_string()
}

// ── XML helpers ─────────────────────────────────────────────────────────────

/// Parse the body of a tag (text between `<` and `>`), returning
/// `(qualified name, is_closing, attributes text)`.
fn parse_tag(body: &str) -> (&str, bool, &str) {
    let trimmed = body.trim();
    let self_closing = trimmed.ends_with('/');
    let trimmed = if self_closing {
        trimmed[..trimmed.len() - 1].trim_end()
    } else {
        trimmed
    };
    let (closing, rest) = match trimmed.strip_prefix('/') {
        Some(r) => (true, r.trim_start()),
        None => (false, trimmed),
    };
    let name_end = rest
        .find(|c: char| c.is_whitespace())
        .unwrap_or(rest.len());
    let (name, attrs) = rest.split_at(name_end);
    (name, closing, attrs)
}

/// Find the next opening tag `<name ...>` in `s`, requiring a tag-name
/// boundary so `<c` does not match `<cols`.
fn find_open_tag(s: &str, name: &str) -> Option<usize> {
    let mut search = 0usize;
    while let Some(p) = s[search..].find('<') {
        let start = search + p;
        let after = &s[start + 1..];
        if let Some(rest) = after.strip_prefix(name) {
            let boundary = rest
                .chars()
                .next()
                .map(|c| c.is_whitespace() || c == '>' || c == '/')
                .unwrap_or(false);
            if boundary {
                return Some(start);
            }
        }
        search = start + 1;
    }
    None
}

/// Decode the basic XML entities and numeric character references.
fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 1..];
        if let Some(end) = after.find(';') {
            let entity = &after[..end];
            let decoded: Option<char> = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32),
                _ => None,
            };
            if let Some(c) = decoded {
                out.push(c);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Extract the value of an attribute from a tag's attributes text.
fn attr_value(attrs: &str, key: &str) -> Option<String> {
    let mut rest = attrs;
    while let Some(pos) = rest.find(key) {
        let before_ok = pos == 0
            || rest[..pos]
                .chars()
                .last()
                .map(|c| c.is_whitespace())
                .unwrap_or(true);
        let after = &rest[pos + key.len()..];
        let after_trim = after.trim_start();
        if before_ok {
            if let Some(eq_rest) = after_trim.strip_prefix('=') {
                let val_trim = eq_rest.trim_start();
                if let Some(quote) = val_trim.chars().next() {
                    if quote == '"' || quote == '\'' {
                        let inner = &val_trim[quote.len_utf8()..];
                        if let Some(end) = inner.find(quote) {
                            return Some(decode_entities(&inner[..end]));
                        }
                    }
                }
            }
        }
        rest = &rest[pos + key.len()..];
    }
    None
}

// ── Word (.docx) ────────────────────────────────────────────────────────────

fn extract_docx_text(bytes: &[u8]) -> Result<String, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("not a valid .docx archive: {e}"))?;
    let mut xml = String::new();
    {
        let entry = archive
            .by_name("word/document.xml")
            .map_err(|_| "missing word/document.xml".to_string())?;
        entry
            .take(MAX_XML_BYTES as u64)
            .read_to_string(&mut xml)
            .map_err(|e| format!("failed to read document.xml: {e}"))?;
    }
    let text = word_xml_text(&xml);
    if text.trim().is_empty() {
        return Err("document contains no extractable text".to_string());
    }
    Ok(text)
}

/// Convert WordprocessingML (`word/document.xml`) to readable text.
fn word_xml_text(xml: &str) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    let mut in_text = false;

    while i < xml.len() {
        if xml.as_bytes()[i] == b'<' {
            // Comments are skipped whole.
            if xml[i..].starts_with("<!--") {
                match xml[i + 4..].find("-->") {
                    Some(end) => {
                        i = i + 4 + end + 3;
                        continue;
                    }
                    None => break,
                }
            }
            let Some(rel_end) = xml[i + 1..].find('>') else {
                break;
            };
            let end = i + 1 + rel_end + 1;
            let body = &xml[i + 1..end - 1];
            let self_closing = body.trim_end().ends_with('/');
            let (name, closing, _attrs) = parse_tag(body);
            match name {
                "w:t" => {
                    in_text = !closing && !self_closing;
                }
                "w:tab" if !closing => out.push('\t'),
                "w:br" | "w:cr" if !closing => out.push('\n'),
                "w:tc" if closing => out.push('\t'),
                "w:p" | "w:tr" if closing => out.push('\n'),
                _ => {}
            }
            i = end;
            continue;
        }
        let next_lt = xml[i..].find('<').map(|p| i + p).unwrap_or(xml.len());
        if in_text && next_lt > i {
            out.push_str(&decode_entities(&xml[i..next_lt]));
        }
        i = next_lt;
    }
    normalize_text(&out, MAX_TEXT_CHARS)
}

// ── Excel (.xlsx) ───────────────────────────────────────────────────────────

fn read_zip_string(archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>, name: &str) -> Option<String> {
    let entry = archive.by_name(name).ok()?;
    let mut buf = Vec::new();
    entry.take(MAX_XML_BYTES as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_xlsx_text(bytes: &[u8]) -> Result<String, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("not a valid .xlsx archive: {e}"))?;
    let shared = read_zip_string(&mut archive, "xl/sharedStrings.xml")
        .map(|xml| parse_shared_strings(&xml))
        .unwrap_or_default();
    let workbook = read_zip_string(&mut archive, "xl/workbook.xml")
        .ok_or_else(|| "missing xl/workbook.xml".to_string())?;
    let rels = read_zip_string(&mut archive, "xl/_rels/workbook.xml.rels")
        .map(|xml| parse_rels(&xml))
        .unwrap_or_default();
    let mut sheets = parse_workbook_sheets(&workbook, &rels);
    if sheets.is_empty() {
        // No usable relationship targets: fall back to any worksheet entries.
        let mut names: Vec<String> = (0..archive.len())
            .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
            .filter(|n| n.starts_with("xl/worksheets/") && n.ends_with(".xml"))
            .collect();
        names.sort();
        sheets = names
            .into_iter()
            .enumerate()
            .map(|(i, path)| (format!("Sheet {}", i + 1), path))
            .collect();
    }

    let mut out = String::new();
    for (name, path) in sheets {
        let Some(xml) = read_zip_string(&mut archive, &path) else {
            continue;
        };
        let text = sheet_xml_text(&xml, &shared);
        out.push_str(&format!("Sheet: {name}\n"));
        out.push_str(&text);
        out.push('\n');
    }
    let normalized = normalize_text(&out, MAX_TEXT_CHARS);
    if normalized.trim().is_empty() {
        return Err("spreadsheet contains no extractable cells".to_string());
    }
    Ok(normalized)
}

fn parse_shared_strings(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = find_open_tag(rest, "si") {
        let after = &rest[pos + 3..];
        let Some(gt) = after.find('>') else { break };
        let self_closing = after[..gt].trim_end().ends_with('/');
        if self_closing {
            out.push(String::new());
            rest = &after[gt + 1..];
            continue;
        }
        let inner_start = gt + 1;
        let Some(close_rel) = after[inner_start..].find("</si>") else {
            break;
        };
        let inner = &after[inner_start..inner_start + close_rel];
        out.push(collect_t_text(inner));
        rest = &after[inner_start + close_rel + 5..];
    }
    out
}

fn parse_rels(xml: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut rest = xml;
    while let Some(pos) = find_open_tag(rest, "Relationship") {
        let after = &rest[pos + 1..];
        let Some(gt) = after.find('>') else { break };
        let body = &after[..gt];
        if let (Some(id), Some(target)) = (attr_value(body, "Id"), attr_value(body, "Target")) {
            map.insert(id, normalize_zip_target(&target));
        }
        rest = &after[gt + 1..];
    }
    map
}

fn normalize_zip_target(target: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let cleaned = segments.join("/");
    if cleaned.starts_with("xl/") {
        cleaned
    } else {
        format!("xl/{cleaned}")
    }
}

fn parse_workbook_sheets(xml: &str, rels: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = find_open_tag(rest, "sheet") {
        let after = &rest[pos + 1..];
        let Some(gt) = after.find('>') else { break };
        let body = &after[..gt];
        let name = attr_value(body, "name").unwrap_or_else(|| "Sheet".to_string());
        let rid = attr_value(body, "r:id").or_else(|| attr_value(body, "id"));
        if let Some(path) = rid.and_then(|id| rels.get(&id).cloned()) {
            out.push((name, path));
        }
        rest = &after[gt + 1..];
    }
    out
}

/// Convert one worksheet XML document into tab-separated rows.
fn sheet_xml_text(xml: &str, shared: &[String]) -> String {
    let mut out = String::new();
    let mut rest = xml;
    let mut row_count = 0usize;

    while let Some(row_pos) = find_open_tag(rest, "row") {
        let after_row = &rest[row_pos + 3..];
        let Some(row_gt) = after_row.find('>') else { break };
        let row_self_closing = after_row[..row_gt].trim_end().ends_with('/');
        let row_inner: &str;
        let next_rest: &str;
        if row_self_closing {
            row_inner = "";
            next_rest = &after_row[row_gt + 1..];
        } else {
            let inner_start = row_gt + 1;
            let Some(close_rel) = after_row[inner_start..].find("</row>") else {
                break;
            };
            row_inner = &after_row[inner_start..inner_start + close_rel];
            next_rest = &after_row[inner_start + close_rel + 6..];
        }

        row_count += 1;
        if row_count > MAX_EXCEL_ROWS {
            out.push_str("… (more rows truncated)\n");
            break;
        }

        let mut line = String::new();
        let mut next_col = 0usize;
        let mut wrote_cell = false;
        let mut cell_rest = row_inner;
        while let Some(cell_pos) = find_open_tag(cell_rest, "c") {
            let after_c = &cell_rest[cell_pos + 1..];
            let Some(cell_gt) = after_c.find('>') else { break };
            let body = &after_c[..cell_gt];
            let cell_self_closing = body.trim_end().ends_with('/');
            let inner: &str;
            let next_cell: &str;
            if cell_self_closing {
                inner = "";
                next_cell = &after_c[cell_gt + 1..];
            } else {
                let inner_start = cell_gt + 1;
                match after_c[inner_start..].find("</c>") {
                    Some(close_rel) => {
                        inner = &after_c[inner_start..inner_start + close_rel];
                        next_cell = &after_c[inner_start + close_rel + 4..];
                    }
                    None => {
                        inner = &after_c[inner_start..];
                        next_cell = "";
                    }
                }
            }

            let target_col = attr_value(body, "r")
                .and_then(|r| column_index(&r))
                .unwrap_or(next_col);
            if target_col >= MAX_EXCEL_COLS {
                cell_rest = next_cell;
                continue;
            }
            if wrote_cell {
                while next_col <= target_col {
                    line.push('\t');
                    next_col += 1;
                }
            } else {
                while next_col < target_col {
                    line.push('\t');
                    next_col += 1;
                }
            }

            let cell_type = attr_value(body, "t").unwrap_or_default();
            let raw_v = extract_tag_text(inner, "v").unwrap_or_default();
            let value = match cell_type.as_str() {
                "s" => raw_v
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| shared.get(i).cloned())
                    .unwrap_or_default(),
                "inlineStr" => collect_t_text(inner),
                "b" => match raw_v.trim() {
                    "1" => "TRUE".to_string(),
                    "0" => "FALSE".to_string(),
                    other => other.to_string(),
                },
                "e" => raw_v.trim().to_string(),
                "str" => raw_v.trim().to_string(),
                _ => {
                    if raw_v.trim().is_empty() {
                        collect_t_text(inner)
                    } else {
                        raw_v.trim().to_string()
                    }
                }
            };
            let value: String = value
                .chars()
                .map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c })
                .collect();
            line.push_str(&value);
            next_col = target_col + 1;
            wrote_cell = true;
            cell_rest = next_cell;
        }

        out.push_str(line.trim_end_matches('\t'));
        out.push('\n');
        rest = next_rest;
    }
    out
}

/// 0-based column index from an A1-style cell reference (`"C2"` → 2).
fn column_index(reference: &str) -> Option<usize> {
    let mut index: usize = 0;
    let mut saw_letter = false;
    for ch in reference.chars() {
        if ch.is_ascii_alphabetic() {
            saw_letter = true;
            let digit = ch.to_ascii_uppercase() as usize - 'A' as usize + 1;
            index = index.checked_mul(26)?.checked_add(digit)?;
        } else {
            break;
        }
    }
    if saw_letter {
        Some(index - 1)
    } else {
        None
    }
}

/// Collect the text of every `<t>` element inside `inner`.
fn collect_t_text(inner: &str) -> String {
    let mut out = String::new();
    let mut rest = inner;
    while let Some(pos) = find_open_tag(rest, "t") {
        let after = &rest[pos + 2..];
        let Some(gt) = after.find('>') else { break };
        if after[..gt].trim_end().ends_with('/') {
            rest = &after[gt + 1..];
            continue;
        }
        let start = gt + 1;
        let Some(close_rel) = after[start..].find("</t>") else {
            break;
        };
        out.push_str(&decode_entities(&after[start..start + close_rel]));
        rest = &after[start + close_rel + 4..];
    }
    out
}

/// Extract and decode the text of the first `<name>…</name>` element.
fn extract_tag_text(inner: &str, name: &str) -> Option<String> {
    let pos = find_open_tag(inner, name)?;
    let after = &inner[pos + name.len()..];
    let gt = after.find('>')?;
    if after[..gt].trim_end().ends_with('/') {
        return Some(String::new());
    }
    let start = gt + 1;
    let close = format!("</{name}>");
    let end = after[start..].find(&close)?;
    Some(decode_entities(&after[start..start + end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify() {
        assert_eq!(classify(Some("image/png"), "a.png"), Some(PreviewTarget::Image));
        assert_eq!(classify(Some("image/svg+xml"), "a.svg"), None);
        assert_eq!(classify(Some("video/mp4"), "a.bin"), Some(PreviewTarget::Video));
        assert_eq!(classify(Some("application/pdf"), "a"), Some(PreviewTarget::Pdf));
        assert_eq!(classify(Some("text/plain"), "a"), Some(PreviewTarget::Text));
        assert_eq!(classify(Some("application/json"), "a"), Some(PreviewTarget::Text));
        assert_eq!(
            classify(Some("application/octet-stream"), "notes.txt"),
            Some(PreviewTarget::Text)
        );
        assert_eq!(
            classify(None, "report.docx"),
            Some(PreviewTarget::Word)
        );
        assert_eq!(
            classify(None, "data.xlsx"),
            Some(PreviewTarget::Excel)
        );
        assert_eq!(classify(Some("application/zip"), "a.zip"), None);
        assert_eq!(classify(Some("audio/mpeg"), "a.mp3"), None);
    }

    #[test]
    fn test_target_kind() {
        assert_eq!(PreviewTarget::Image.kind(), PreviewKind::Thumbnail);
        assert_eq!(PreviewTarget::Video.kind(), PreviewKind::Thumbnail);
        assert_eq!(PreviewTarget::Pdf.kind(), PreviewKind::Thumbnail);
        assert_eq!(PreviewTarget::Text.kind(), PreviewKind::Text);
        assert_eq!(PreviewTarget::Word.kind(), PreviewKind::Text);
        assert_eq!(PreviewTarget::Excel.kind(), PreviewKind::Text);
    }

    #[test]
    fn test_normalize_text() {
        let raw = "a\r\nb\r\n\r\n\r\n\r\nc\u{0}d";
        let out = normalize_text(raw, 100);
        assert_eq!(out, "a\nb\n\ncd");
    }

    #[test]
    fn test_normalize_text_truncates() {
        let raw = "abcdefghij";
        let out = normalize_text(raw, 4);
        assert_eq!(out, "abcd\n…");
    }

    #[test]
    fn test_decode_entities() {
        assert_eq!(decode_entities("a &amp; b &lt;c&gt; &#65; &#x42; &unknown;"), "a & b <c> A B &unknown;");
    }

    #[test]
    fn test_attr_value() {
        let attrs = r#" r="C2" t="s" name="My Sheet""#;
        assert_eq!(attr_value(attrs, "r").as_deref(), Some("C2"));
        assert_eq!(attr_value(attrs, "t").as_deref(), Some("s"));
        assert_eq!(attr_value(attrs, "name").as_deref(), Some("My Sheet"));
        assert_eq!(attr_value(attrs, "missing"), None);
    }

    #[test]
    fn test_column_index() {
        assert_eq!(column_index("A1"), Some(0));
        assert_eq!(column_index("C2"), Some(2));
        assert_eq!(column_index("AA1"), Some(26));
        assert_eq!(column_index("1"), None);
    }

    #[test]
    fn test_word_xml_text() {
        let xml = r#"<?xml version="1.0"?><w:document><w:body><w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:t xml:space="preserve"> world &amp; co</w:t></w:r></w:p><w:p><w:r><w:t>Second</w:t></w:r></w:p></w:body></w:document>"#;
        let text = word_xml_text(xml);
        assert_eq!(text, "Hello world & co\nSecond");
    }

    #[test]
    fn test_sheet_xml_text() {
        let shared = vec!["Name".to_string(), "Alice".to_string()];
        let xml = r#"<worksheet><sheetData>
            <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>42</v></c></row>
            <row r="2"><c r="A2" t="s"><v>1</v></c><c r="C2" t="inlineStr"><is><t>note</t></is></c></row>
        </sheetData></worksheet>"#;
        let text = sheet_xml_text(xml, &shared);
        assert_eq!(text, "Name\t42\nAlice\t\tnote\n");
    }

    #[test]
    fn test_normalize_zip_target() {
        assert_eq!(normalize_zip_target("worksheets/sheet1.xml"), "xl/worksheets/sheet1.xml");
        assert_eq!(normalize_zip_target("/xl/worksheets/sheet1.xml"), "xl/worksheets/sheet1.xml");
        assert_eq!(normalize_zip_target("../worksheets/sheet1.xml"), "xl/worksheets/sheet1.xml");
    }

    #[test]
    fn test_extract_docx_text_rejects_non_zip() {
        assert!(extract_docx_text(b"not a zip").is_err());
    }

    #[tokio::test]
    async fn test_generate_text_from_bytes() {
        let out = generate(
            &PreviewInput::Bytes(b"hello\r\nworld"),
            PreviewTarget::Text,
            "a.txt",
        )
        .await
        .unwrap();
        assert_eq!(out.kind, PreviewKind::Text);
        assert_eq!(out.mime_type, "text/plain");
        assert_eq!(String::from_utf8(out.content).unwrap(), "hello\nworld");
    }
}
