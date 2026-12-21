//! `ReadMediaFile` — return an image or video as content parts.
//!
//! The TypeScript tool is skipped when the model has neither `image_in` nor
//! `video_in`. This port does the same: [`ReadMediaFileTool::new`] returns
//! `None` in that case. Model capability flags are not in the Rust config
//! yet, so hosts that always want images pass `image_in: true`.

use std::path::Path;

use async_trait::async_trait;
use lmcode_llm::message::{ContentPart, ImageUrl};
use serde_json::{Value, json};

use super::{Tool, ToolResult, resolve_path};

const MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;
const SNIFF_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    Video,
    Text,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadFileClass {
    Text,
    Image(&'static str),
    Video(&'static str),
    Binary,
}

struct FileType {
    kind: MediaKind,
    mime: &'static str,
}

const NON_TEXT_SUFFIXES: &[&str] = &[
    "pdf", "doc", "docx", "docm", "xls", "xlsx", "xlsm", "ppt", "pptx", "zip", "gz", "tar", "tgz",
    "7z", "rar", "bz2", "xz", "exe", "dll", "so", "dylib", "wasm", "sqlite", "sqlite3", "db",
    "mp3", "wav", "ogg", "flac", "aac", "m4a", "ttf", "otf", "woff", "woff2", "class", "jar",
    "pyc", "o", "a", "lib",
];

pub struct ReadMediaFileTool {
    image_in: bool,
    video_in: bool,
    description: String,
}

impl ReadMediaFileTool {
    /// `None` when the model cannot accept images or video. That matches
    /// the TypeScript `SkipThisTool` constructor failure.
    pub fn new(image_in: bool, video_in: bool) -> Option<Self> {
        if !image_in && !video_in {
            return None;
        }
        Some(Self {
            image_in,
            video_in,
            description: build_description(image_in, video_in),
        })
    }
}

fn build_description(image_in: bool, video_in: bool) -> String {
    let mut lines = vec![
        "Read an image or video file and return it to the model.".to_string(),
        "Relative paths resolve against the working directory. Text files are not supported; use Read for those.".to_string(),
    ];
    match (image_in, video_in) {
        (true, true) => {
            lines.push(
                "- This tool supports image and video files for the current model.".to_string(),
            );
        }
        (true, false) => {
            lines.push("- This tool supports image files for the current model.".to_string());
            lines.push("- Video files are not supported by the current model.".to_string());
        }
        (false, true) => {
            lines.push("- This tool supports video files for the current model.".to_string());
            lines.push("- Image files are not supported by the current model.".to_string());
        }
        (false, false) => {}
    }
    lines.join("\n")
}

pub(crate) fn media_size_error(path: &str, len: u64) -> Option<String> {
    if len == 0 {
        Some(format!("\"{path}\" is empty."))
    } else if len > MAX_MEDIA_BYTES {
        Some(format!(
            "\"{path}\" is {len} bytes, which exceeds the maximum 100MB for media files."
        ))
    } else {
        None
    }
}

fn detect_ftyp_type(header: &[u8]) -> FileType {
    if header.len() >= 12 {
        let brand = &header[8..12];
        if matches!(
            brand,
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
        ) {
            return FileType {
                kind: MediaKind::Image,
                mime: "image/heic",
            };
        }
        if matches!(brand, b"avif" | b"avis") {
            return FileType {
                kind: MediaKind::Image,
                mime: "image/avif",
            };
        }
        if brand == b"qt  " {
            return FileType {
                kind: MediaKind::Video,
                mime: "video/quicktime",
            };
        }
    }
    FileType {
        kind: MediaKind::Video,
        mime: "video/mp4",
    }
}

fn detect_file_type(path: &str, header: &[u8]) -> FileType {
    if header.starts_with(&[0x89, b'P', b'N', b'G']) {
        return FileType {
            kind: MediaKind::Image,
            mime: "image/png",
        };
    }
    if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return FileType {
            kind: MediaKind::Image,
            mime: "image/jpeg",
        };
    }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        return FileType {
            kind: MediaKind::Image,
            mime: "image/gif",
        };
    }
    if header.len() >= 12 && header.starts_with(b"RIFF") && &header[8..12] == b"WEBP" {
        return FileType {
            kind: MediaKind::Image,
            mime: "image/webp",
        };
    }
    if header.len() >= 12 && header.starts_with(b"RIFF") && &header[8..12] == b"AVI " {
        return FileType {
            kind: MediaKind::Video,
            mime: "video/x-msvideo",
        };
    }
    if header.starts_with(b"BM") && header.len() >= 26 {
        return FileType {
            kind: MediaKind::Image,
            mime: "image/bmp",
        };
    }
    if header.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        return FileType {
            kind: MediaKind::Image,
            mime: "image/x-icon",
        };
    }
    if header.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || header.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        return FileType {
            kind: MediaKind::Image,
            mime: "image/tiff",
        };
    }
    if header.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        let mime = if header.windows(4).any(|w| w == b"webm") {
            "video/webm"
        } else {
            "video/x-matroska"
        };
        return FileType {
            kind: MediaKind::Video,
            mime,
        };
    }
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        return detect_ftyp_type(header);
    }
    if header.starts_with(b"%PDF-") || header.starts_with(&[0x50, 0x4B, 0x03, 0x04]) {
        return FileType {
            kind: MediaKind::Unknown,
            mime: "application/octet-stream",
        };
    }
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if NON_TEXT_SUFFIXES.contains(&extension.as_str()) {
        return FileType {
            kind: MediaKind::Unknown,
            mime: "application/octet-stream",
        };
    }
    if matches!(
        extension.as_str(),
        "txt" | "md" | "rs" | "ts" | "js" | "json" | "toml" | "py" | "html" | "css" | "csv"
    ) || (!header.contains(&0)
        && match std::str::from_utf8(header) {
            Ok(_) => true,
            Err(err) => err.error_len().is_none(),
        })
    {
        return FileType {
            kind: MediaKind::Text,
            mime: "text/plain",
        };
    }
    FileType {
        kind: MediaKind::Unknown,
        mime: "application/octet-stream",
    }
}

pub(crate) fn classify_for_read(path: &str, header: &[u8]) -> ReadFileClass {
    let ft = detect_file_type(path, header);
    match ft.kind {
        MediaKind::Image => ReadFileClass::Image(ft.mime),
        MediaKind::Video => ReadFileClass::Video(ft.mime),
        MediaKind::Text => ReadFileClass::Text,
        MediaKind::Unknown => ReadFileClass::Binary,
    }
}

fn png_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 24 || &data[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(data[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(data[20..24].try_into().ok()?);
    if width == 0 || height == 0 {
        None
    } else {
        Some((width, height))
    }
}

fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < data.len() {
        while i < data.len() && data[i] != 0xFF {
            i += 1;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if matches!(marker, 0x01 | 0xD0..=0xD8) {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 && i + 7 <= data.len() {
            let height = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
            let width = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            if width > 0 && height > 0 {
                return Some((width, height));
            }
        }
        i += seg_len;
    }
    None
}

fn gif_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 10 || !(data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        return None;
    }
    let width = u16::from_le_bytes([data[6], data[7]]) as u32;
    let height = u16::from_le_bytes([data[8], data[9]]) as u32;
    (width > 0 && height > 0).then_some((width, height))
}

fn bmp_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 26 || !data.starts_with(b"BM") {
        return None;
    }
    let width = i32::from_le_bytes(data[18..22].try_into().ok()?);
    let height = i32::from_le_bytes(data[22..26].try_into().ok()?).unsigned_abs();
    if width > 0 && height > 0 {
        Some((width as u32, height))
    } else {
        None
    }
}

fn webp_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 30 || !data.starts_with(b"RIFF") || &data[8..12] != b"WEBP" {
        return None;
    }
    match &data[12..16] {
        b"VP8X" => {
            let w = 1 + (data[24] as u32 | ((data[25] as u32) << 8) | ((data[26] as u32) << 16));
            let h = 1 + (data[27] as u32 | ((data[28] as u32) << 8) | ((data[29] as u32) << 16));
            Some((w, h))
        }
        b"VP8 " if data.len() >= 30 && data[23..26] == [0x9D, 0x01, 0x2A] => {
            let w = (u16::from_le_bytes([data[26], data[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([data[28], data[29]]) & 0x3FFF) as u32;
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8L" if data.len() >= 25 && data[20] == 0x2F => {
            let bits = u32::from_le_bytes(data[21..25].try_into().ok()?);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h))
        }
        _ => None,
    }
}

fn sniff_image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    png_dimensions(data)
        .or_else(|| jpeg_dimensions(data))
        .or_else(|| gif_dimensions(data))
        .or_else(|| webp_dimensions(data))
        .or_else(|| bmp_dimensions(data))
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn system_summary(kind: MediaKind, mime: &str, len: u64, dimensions: Option<(u32, u32)>) -> String {
    let kind_name = match kind {
        MediaKind::Image => "image",
        MediaKind::Video => "video",
        MediaKind::Text | MediaKind::Unknown => "file",
    };
    let mut parts = vec![
        format!("Read {kind_name} file."),
        format!("Mime type: {mime}."),
        format!("Size: {len} bytes."),
    ];
    if kind == MediaKind::Image
        && let Some((width, height)) = dimensions
    {
        parts.push(format!("Original dimensions: {width}x{height} pixels."));
        parts.push(
            "If you need to output coordinates, output relative coordinates first and compute absolute coordinates using the original image size.".to_string(),
        );
    }
    parts.push(
        "If you generate or edit images or videos via commands or scripts, read the result back immediately before continuing.".to_string(),
    );
    format!("<system>{}</system>", parts.join(" "))
}

#[async_trait]
impl Tool for ReadMediaFileTool {
    fn name(&self) -> &str {
        "ReadMediaFile"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to an image or video file. Relative paths resolve against the working directory; a path outside the working directory must be absolute. Directories and text files are not supported."
                }
            },
            "required": ["path"]
        })
    }

    fn requires_approval(&self) -> bool {
        false
    }

    fn read_only(&self) -> bool {
        true
    }

    fn concurrent_safe(&self) -> bool {
        true
    }

    fn declared_file_accesses(&self, arguments: &Value) -> Vec<crate::permission::FileAccess> {
        super::path_access(arguments, "path", crate::permission::FileOperation::Read)
    }

    async fn execute(&self, arguments: &Value, cwd: &Path) -> Result<String, String> {
        let result = self.execute_rich(arguments, cwd).await?;
        if result.ok {
            Ok(result.text)
        } else {
            Err(result.text)
        }
    }

    async fn execute_rich(&self, arguments: &Value, cwd: &Path) -> Result<ToolResult, String> {
        let path = arguments["path"]
            .as_str()
            .filter(|path| !path.is_empty())
            .ok_or("File path cannot be empty.")?;
        if let Some(message) = crate::permission::sensitive_file_block_in(path, cwd) {
            return Ok(ToolResult::failure(message));
        }
        let resolved = resolve_path(path, cwd);
        let file = match tokio::fs::File::open(&resolved).await {
            Ok(file) => file,
            Err(error) => {
                return Ok(ToolResult::failure(format!(
                    "Failed to read {path}: {error}"
                )));
            }
        };
        let meta = match file.metadata().await {
            Ok(meta) => meta,
            Err(error) => {
                return Ok(ToolResult::failure(format!(
                    "Failed to read {path}: {error}"
                )));
            }
        };
        if !meta.is_file() {
            return Ok(ToolResult::failure(format!(
                "\"{path}\" is not a regular file."
            )));
        }
        if let Some(message) = media_size_error(path, meta.len()) {
            return Ok(ToolResult::failure(message));
        }
        let mut data = Vec::with_capacity(meta.len() as usize);
        {
            use tokio::io::AsyncReadExt;
            if let Err(error) = file
                .take(MAX_MEDIA_BYTES.saturating_add(1))
                .read_to_end(&mut data)
                .await
            {
                return Ok(ToolResult::failure(format!(
                    "Failed to read {path}: {error}"
                )));
            }
        }
        if let Some(message) = media_size_error(path, data.len() as u64) {
            return Ok(ToolResult::failure(message));
        }
        let sniffed = data.len().min(SNIFF_BYTES);
        let file_type = detect_file_type(path, &data[..sniffed]);
        let message = match file_type.kind {
            MediaKind::Text => Some(format!(
                "\"{path}\" is a text file. Use Read to read text files."
            )),
            MediaKind::Unknown => Some(format!(
                "\"{path}\" is not a supported image or video file. Use Read for text files, or Bash or an MCP tool for other binary formats."
            )),
            MediaKind::Image if !self.image_in => Some(
                "The current model does not support image input. Tell the user to use a model with image input capability.".to_string(),
            ),
            MediaKind::Video if !self.video_in => Some(
                "The current model does not support video input. Tell the user to use a model with video input capability.".to_string(),
            ),
            MediaKind::Image | MediaKind::Video => None,
        };
        if let Some(message) = message {
            return Ok(ToolResult::failure(message));
        }
        let dimensions = if file_type.kind == MediaKind::Image {
            sniff_image_dimensions(&data)
        } else {
            None
        };
        let summary = system_summary(
            file_type.kind,
            file_type.mime,
            data.len() as u64,
            dimensions,
        );
        let tag = if file_type.kind == MediaKind::Image {
            "image"
        } else {
            "video"
        };
        let shown = escape_xml_attr(&resolved.display().to_string());
        let encoded = base64_encode(&data);
        let url = format!("data:{};base64,{encoded}", file_type.mime);
        let media = if file_type.kind == MediaKind::Image {
            ContentPart::ImageUrl {
                image_url: ImageUrl { url, id: None },
            }
        } else {
            ContentPart::VideoUrl {
                video_url: ImageUrl { url, id: None },
            }
        };
        Ok(ToolResult::parts(
            vec![
                ContentPart::Text { text: summary },
                ContentPart::Text {
                    text: format!("<{tag} path=\"{shown}\">"),
                },
                media,
                ContentPart::Text {
                    text: format!("</{tag}>"),
                },
            ],
            true,
        ))
    }
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        let chunk =
            ((data[index] as u32) << 16) | ((data[index + 1] as u32) << 8) | data[index + 2] as u32;
        out.push(TABLE[((chunk >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((chunk >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(chunk & 0x3F) as usize] as char);
        index += 3;
    }
    let rest = data.len() - index;
    if rest == 1 {
        let chunk = (data[index] as u32) << 16;
        out.push(TABLE[((chunk >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rest == 2 {
        let chunk = ((data[index] as u32) << 16) | ((data[index + 1] as u32) << 8);
        out.push(TABLE[((chunk >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((chunk >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1x1 PNG. IHDR width and height are 1.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x50, 0x0F, 0x00, 0x04, 0x85, 0x01, 0x80, 0x84, 0xA9, 0x8C, 0x21, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn skips_construction_without_a_media_capability() {
        assert!(ReadMediaFileTool::new(false, false).is_none());
        let tool = ReadMediaFileTool::new(true, false).unwrap();
        assert_eq!(tool.name(), "ReadMediaFile");
        assert!(tool.description().contains("image files"));
        assert!(tool.description().contains("Video files are not supported"));
        let path = tool.parameters_schema()["properties"]["path"]["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(path.to_lowercase().contains("working directory"));
        assert!(path.to_lowercase().contains("text file"));
        assert!(!path.starts_with("Absolute path"));
    }

    #[test]
    fn size_guard_names_empty_and_the_100mb_cap() {
        assert!(media_size_error("shot.png", 0).unwrap().contains("empty"));
        let huge = media_size_error("shot.png", MAX_MEDIA_BYTES + 1).unwrap();
        assert!(huge.contains("100MB"), "{huge}");
        assert!(huge.contains(&(MAX_MEDIA_BYTES + 1).to_string()));
    }

    #[tokio::test]
    async fn png_result_carries_the_system_summary_and_an_image_part() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.png");
        tokio::fs::write(&path, PNG_1X1).await.unwrap();
        let tool = ReadMediaFileTool::new(true, false).unwrap();
        let result = tool
            .execute_rich(&json!({"path": "sample.png"}), dir.path())
            .await
            .unwrap();
        assert!(result.ok);
        assert!(result.text.contains("<system>"), "{}", result.text);
        assert!(result.text.contains("image/png"), "{}", result.text);
        assert!(
            result.text.contains(&format!("{} bytes", PNG_1X1.len())),
            "{}",
            result.text
        );
        assert!(result.text.contains("1x1 pixels"), "{}", result.text);
        assert!(
            result.text.contains("relative coordinates first"),
            "{}",
            result.text
        );
        assert!(
            result.text.contains("read the result back"),
            "{}",
            result.text
        );
        assert!(result.text.contains("<image path="), "{}", result.text);
        assert!(result.text.contains("</image>"), "{}", result.text);
        assert!(result.content.iter().any(|part| matches!(
            part,
            ContentPart::ImageUrl { image_url } if image_url.url.starts_with("data:image/png;base64,")
        )));
    }

    #[tokio::test]
    async fn text_and_unknown_files_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("notes.txt"), "hello")
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("blob.bin"), [0, 1, 2, 3, 4])
            .await
            .unwrap();
        let tool = ReadMediaFileTool::new(true, true).unwrap();
        let text = tool
            .execute_rich(&json!({"path": "notes.txt"}), dir.path())
            .await
            .unwrap();
        assert!(!text.ok);
        assert!(text.text.contains("is a text file"));
        assert!(text.text.contains("Use Read"));
        let unknown = tool
            .execute_rich(&json!({"path": "blob.bin"}), dir.path())
            .await
            .unwrap();
        assert!(!unknown.ok);
        assert!(unknown.text.contains("not a supported image or video file"));
        assert!(!unknown.text.contains("Python tools"));
    }

    #[tokio::test]
    async fn video_without_capability_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut header = vec![0, 0, 0, 0x18];
        header.extend_from_slice(b"ftypisom");
        header.extend_from_slice(&[0, 0, 0, 0]);
        tokio::fs::write(dir.path().join("clip.mp4"), &header)
            .await
            .unwrap();
        let tool = ReadMediaFileTool::new(true, false).unwrap();
        let result = tool
            .execute_rich(&json!({"path": "clip.mp4"}), dir.path())
            .await
            .unwrap();
        assert!(!result.ok);
        assert!(
            result.text.to_lowercase().contains("video input"),
            "{}",
            result.text
        );
    }

    #[test]
    fn classifies_heic_avif_pdf_and_sniffs_jpeg_dimensions() {
        let heic = [
            0, 0, 0, 0x18, b'f', b't', b'y', b'p', b'h', b'e', b'i', b'c',
        ];
        let heic_type = detect_file_type("photo.heic", &heic);
        assert_eq!(heic_type.kind, MediaKind::Image);
        assert_eq!(heic_type.mime, "image/heic");

        let avif = [
            0, 0, 0, 0x18, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f',
        ];
        let avif_type = detect_file_type("photo.avif", &avif);
        assert_eq!(avif_type.kind, MediaKind::Image);
        assert_eq!(avif_type.mime, "image/avif");

        let pdf_type = detect_file_type("doc.pdf", b"%PDF-1.7\n");
        assert_eq!(pdf_type.kind, MediaKind::Unknown);

        // SOI + APP1(8 bytes) + SOF0 (width=320, height=240) + EOI
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x06, 0x45, 0x78, 0x69, 0x66, 0xFF, 0xC0, 0x00, 0x0B,
            0x08, 0x00, 0xF0, 0x01, 0x40, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9,
        ];
        assert_eq!(sniff_image_dimensions(&jpeg), Some((320, 240)));
        assert_eq!(escape_xml_attr(r#"a&b"c<d>e"#), "a&amp;b&quot;c&lt;d&gt;e");
    }

    #[test]
    fn utf8_multibyte_char_split_across_header_boundary_is_still_text() {
        // 511 ASCII bytes + first 1 byte of a 3-byte Chinese character '中' (0xE4 0xB8 0xAD).
        let mut header = vec![b'a'; 511];
        header.push(0xE4);
        assert_eq!(
            classify_for_read("notes.conf", &header),
            ReadFileClass::Text
        );

        // Truly invalid UTF-8 mid-buffer must still classify as Binary.
        let bad = [b'a', b'b', 0xFF, 0xFE, b'c'];
        assert_eq!(classify_for_read("blob.bin", &bad), ReadFileClass::Binary);
    }
}
