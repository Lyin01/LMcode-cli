//! File, image, Office (DOCX/XLSX/PPTX), PDF, and clipboard attachment handling.
//!
//! Runs 100% in pure Rust with zero Electron/pdfjs/external binary dependencies.

use std::io::Read;
use std::path::{Path, PathBuf};

use image::ImageEncoder;
use quick_xml::Reader;
use quick_xml::events::Event;

pub const MAX_IMAGE_ATTACHMENTS: usize = 8;
pub const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_DOCUMENT_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_EXTRACTED_TEXT_BYTES: usize = 200 * 1024;
const MAX_XML_ENTRY_DECOMPRESSED: u64 = 16 * 1024 * 1024;
/// Cumulative decompressed XML budget across all entries in a single OOXML archive.
const MAX_OOXML_TOTAL_DECOMPRESSED: u64 = 32 * 1024 * 1024;
/// Hard extracted-text budget during OOXML parsing so repeated XLSX sharedStrings
/// cannot amplify a tiny archive into gigabytes before final UTF-8 clipping.
const OOXML_EXTRACTED_TEXT_CAP: usize = MAX_EXTRACTED_TEXT_BYTES + 4096;

#[derive(Debug, Clone)]
pub enum AttachmentKind {
    Image {
        mime: String,
        data_url: String,
        /// Cached GPU texture handle created once on load/paste so `view_composer`
        /// never re-decodes & re-uploads image bytes on every redraw frame.
        preview_handle: iced::widget::image::Handle,
    },
    Document {
        format: String,
        extracted_text: String,
        truncated: bool,
    },
    Text {
        content: String,
        truncated: bool,
    },
}

#[derive(Debug, Clone)]
pub struct PendingAttachment {
    pub id: String,
    pub name: String,
    pub path: Option<PathBuf>,
    pub size_bytes: u64,
    pub kind: AttachmentKind,
}

impl PendingAttachment {
    pub fn summary_badge(&self) -> String {
        let size_kb = (self.size_bytes as f64 / 1024.0).max(0.1);
        match &self.kind {
            AttachmentKind::Image { mime, .. } => {
                let short_mime = mime.strip_prefix("image/").unwrap_or(mime);
                format!("{} ({short_mime}, {size_kb:.0} KB)", self.name)
            }
            AttachmentKind::Document { format, .. } => {
                format!("{} ({format}, {size_kb:.0} KB)", self.name)
            }
            AttachmentKind::Text { .. } => format!("{} ({size_kb:.0} KB)", self.name),
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(self.kind, AttachmentKind::Image { .. })
    }
}

#[derive(Debug, Clone)]
pub enum ClipboardPayload {
    Image(PendingAttachment),
    Text(String),
    Empty,
}

/// Smart Claude-Desktop paste: prefers clipboard image if present, otherwise returns text.
pub fn read_clipboard_smart() -> Result<ClipboardPayload, String> {
    if let Ok(Some(img)) = read_clipboard_image() {
        return Ok(ClipboardPayload::Image(img));
    }
    let mut cb = arboard::Clipboard::new().map_err(|err| format!("剪贴板不可用: {err}"))?;
    match cb.get_text() {
        Ok(text) if !text.is_empty() => Ok(ClipboardPayload::Text(text)),
        _ => Ok(ClipboardPayload::Empty),
    }
}

/// Parse persisted `<attached_document name="...">...</attached_document>` and
/// `<attached_file name="...">...</attached_file>` wrappers out of historical user
/// messages so resumed sessions display crisp attachment chips instead of raw XML.
pub fn extract_attachment_blocks(raw: &str) -> (Vec<String>, String) {
    let mut labels = Vec::new();
    let mut rest = raw;
    loop {
        let trimmed = rest.trim_start();
        let (close_tag, is_doc) = if trimmed.starts_with("<attached_document ") {
            ("</attached_document>", true)
        } else if trimmed.starts_with("<attached_file ") {
            ("</attached_file>", false)
        } else {
            break;
        };
        let Some(open_end) = trimmed.find('>') else {
            break;
        };
        let Some(close_pos) = trimmed[open_end + 1..].find(close_tag) else {
            break;
        };
        let header = &trimmed[..open_end];
        let name = extract_xml_attr(header, "name").unwrap_or_else(|| "附件".to_string());
        let fmt = extract_xml_attr(header, "format");
        let label = match (is_doc, fmt) {
            (true, Some(f)) if !f.is_empty() => format!("{name} ({f})"),
            _ => name,
        };
        labels.push(label);
        rest = &trimmed[open_end + 1 + close_pos + close_tag.len()..];
    }
    if labels.is_empty() {
        (labels, raw.to_string())
    } else {
        (labels, rest.trim().to_string())
    }
}

fn extract_xml_attr(header: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = header.find(&needle)? + needle.len();
    let end = header[start..].find('"')?;
    Some(
        header[start..start + end]
            .replace("&quot;", "\"")
            .replace("&gt;", ">"),
    )
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '>' => out.push_str("&gt;"),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_closing_tag(body: &str, close_tag: &str) -> String {
    if !body.contains(close_tag) {
        return body.to_string();
    }
    let escaped = format!("&lt;{}&gt;", &close_tag[1..close_tag.len() - 1]);
    body.replace(close_tag, &escaped)
}

fn read_file_bounded(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|err| format!("无法读取 {label}: {err}"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("无法读取文件信息 {label}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("不是普通文件: {}", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{label} 超过 {} MiB 限制",
            max_bytes / (1024 * 1024)
        ));
    }
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| format!("无法读取 {label}: {err}"))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "{label} 超过 {} MiB 限制",
            max_bytes / (1024 * 1024)
        ));
    }
    Ok(buf)
}

fn extract_pdf_text_safe(bytes: &[u8], name: &str) -> Result<String, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem(bytes)
    })) {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(err)) => Err(format!("PDF 解析失败 ({name}): {err}")),
        Err(_) => Err(format!(
            "PDF 文件 ({name}) 结构损坏或不受支持，无法提取文本"
        )),
    }
}

pub fn load_attachment_from_path(path: &Path) -> Result<PendingAttachment, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("attachment")
        .to_string();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let id = uuid::Uuid::new_v4().to_string();

    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        let bytes = read_file_bounded(path, MAX_IMAGE_BYTES, &format!("图片 {name}"))?;
        let size_bytes = bytes.len() as u64;
        let mime = sniff_image_mime(&bytes)
            .ok_or_else(|| format!("文件 {name} 不是有效的 PNG/JPEG/GIF/WebP 图片"))?;
        let data_url = format!("data:{mime};base64,{}", encode_base64(&bytes));
        let preview_handle = iced::widget::image::Handle::from_bytes(bytes);
        return Ok(PendingAttachment {
            id,
            name,
            path: Some(path.to_path_buf()),
            size_bytes,
            kind: AttachmentKind::Image {
                mime: mime.to_string(),
                data_url,
                preview_handle,
            },
        });
    }

    match ext.as_str() {
        "pdf" => {
            let bytes = read_file_bounded(path, MAX_DOCUMENT_BYTES, &format!("PDF {name}"))?;
            let size_bytes = bytes.len() as u64;
            let text = extract_pdf_text_safe(&bytes, &name)?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(format!(
                    "该 PDF ({name}) 未包含可提取文字（可能是纯图片扫描件），建议截图后直接粘贴图片附件"
                ));
            }
            let (clipped, truncated) = clip_utf8(trimmed, MAX_EXTRACTED_TEXT_BYTES);
            Ok(PendingAttachment {
                id,
                name,
                path: Some(path.to_path_buf()),
                size_bytes,
                kind: AttachmentKind::Document {
                    format: "PDF".to_string(),
                    extracted_text: clipped,
                    truncated,
                },
            })
        }
        "docx" | "xlsx" | "pptx" => {
            let bytes =
                read_file_bounded(path, MAX_DOCUMENT_BYTES, &format!("Office 文档 {name}"))?;
            let size_bytes = bytes.len() as u64;
            let raw = extract_ooxml_text(&bytes, &ext)?;
            let (clipped, truncated) = clip_utf8(raw.trim(), MAX_EXTRACTED_TEXT_BYTES);
            Ok(PendingAttachment {
                id,
                name,
                path: Some(path.to_path_buf()),
                size_bytes,
                kind: AttachmentKind::Document {
                    format: ext.to_ascii_uppercase(),
                    extracted_text: clipped,
                    truncated,
                },
            })
        }
        _ => {
            let bytes = read_file_bounded(path, MAX_DOCUMENT_BYTES, &format!("文件 {name}"))?;
            let size_bytes = bytes.len() as u64;
            if bytes.iter().take(4096).any(|&b| b == 0) {
                return Err(format!("不支持的二进制文件格式: {name}"));
            }
            let text = String::from_utf8_lossy(&bytes);
            let (clipped, truncated) = clip_utf8(&text, MAX_EXTRACTED_TEXT_BYTES);
            Ok(PendingAttachment {
                id,
                name,
                path: Some(path.to_path_buf()),
                size_bytes,
                kind: AttachmentKind::Text {
                    content: clipped,
                    truncated,
                },
            })
        }
    }
}

/// Try reading an image from the OS clipboard and encoding it as a PNG attachment.
pub fn read_clipboard_image() -> Result<Option<PendingAttachment>, String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|err| format!("无法访问系统剪贴板: {err}"))?;
    let Ok(img) = clipboard.get_image() else {
        return Ok(None);
    };
    let mut png_bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(
            &img.bytes,
            img.width as u32,
            img.height as u32,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|err| format!("剪贴板图片编码失败: {err}"))?;

    let size_bytes = png_bytes.len() as u64;
    if size_bytes > MAX_IMAGE_BYTES {
        return Err("剪贴板图片超过 20 MiB 限制".to_string());
    }
    let timestamp = chrono::Local::now().format("%H%M%S");
    let name = format!("clipboard-{timestamp}.png");
    let data_url = format!("data:image/png;base64,{}", encode_base64(&png_bytes));
    let preview_handle = iced::widget::image::Handle::from_bytes(png_bytes);
    Ok(Some(PendingAttachment {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        path: None,
        size_bytes,
        kind: AttachmentKind::Image {
            mime: "image/png".to_string(),
            data_url,
            preview_handle,
        },
    }))
}

/// Format text + attachments into the final prompt text and image data URLs.
pub fn compose_prompt_with_attachments(
    user_text: &str,
    attachments: &[PendingAttachment],
) -> (String, Vec<String>) {
    let mut sections = Vec::new();
    let mut images = Vec::new();

    for att in attachments {
        match &att.kind {
            AttachmentKind::Image { data_url, .. } => {
                images.push(data_url.clone());
            }
            AttachmentKind::Document {
                format,
                extracted_text,
                truncated,
            } => {
                let note = if *truncated { " (已截断)" } else { "" };
                let safe_name = escape_xml_attr(&att.name);
                let path_attr = att
                    .path
                    .as_ref()
                    .map(|p| format!(" path=\"{}\"", escape_xml_attr(&p.display().to_string())))
                    .unwrap_or_default();
                let safe_body = escape_closing_tag(extracted_text, "</attached_document>");
                sections.push(format!(
                    "<attached_document name=\"{safe_name}\"{path_attr} format=\"{format}\"{note}>\n{safe_body}\n</attached_document>"
                ));
            }
            AttachmentKind::Text { content, truncated } => {
                let note = if *truncated { " (已截断)" } else { "" };
                let safe_name = escape_xml_attr(&att.name);
                let path_attr = att
                    .path
                    .as_ref()
                    .map(|p| format!(" path=\"{}\"", escape_xml_attr(&p.display().to_string())))
                    .unwrap_or_default();
                let safe_body = escape_closing_tag(content, "</attached_file>");
                sections.push(format!(
                    "<attached_file name=\"{safe_name}\"{path_attr}{note}>\n{safe_body}\n</attached_file>"
                ));
            }
        }
    }

    let trimmed = user_text.trim();
    if !trimmed.is_empty() {
        sections.push(trimmed.to_string());
    }
    let combined = if sections.is_empty() && !images.is_empty() {
        "请查看附带的图片。".to_string()
    } else {
        sections.join("\n\n")
    };
    (combined, images)
}

pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn clip_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn read_zip_entry_bounded(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    name: &str,
    remaining_xml_budget: &mut u64,
) -> Option<String> {
    if *remaining_xml_budget == 0 {
        return None;
    }
    let entry = archive.by_name(name).ok()?;
    let cap = MAX_XML_ENTRY_DECOMPRESSED.min(*remaining_xml_budget);
    let mut limited = entry.take(cap.saturating_add(1));
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > cap {
        buf.truncate(cap as usize);
    }
    *remaining_xml_budget = remaining_xml_budget.saturating_sub(buf.len() as u64);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn natural_part_number(name: &str) -> (u32, &str) {
    let stem = name.rsplit('/').next().unwrap_or(name);
    let digits: String = stem.chars().filter(|c| c.is_ascii_digit()).collect();
    let num = digits.parse::<u32>().unwrap_or(u32::MAX);
    (num, name)
}

fn extract_ooxml_text(bytes: &[u8], ext: &str) -> Result<String, String> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|err| format!("无法打开 OOXML 压缩包: {err}"))?;
    let mut xml_budget = MAX_OOXML_TOTAL_DECOMPRESSED;

    if ext == "xlsx" {
        let shared_strings =
            read_zip_entry_bounded(&mut archive, "xl/sharedStrings.xml", &mut xml_budget)
                .map(|xml| parse_xlsx_shared_strings(&xml))
                .unwrap_or_default();
        let mut sheets: Vec<String> = Vec::new();
        for i in 0..archive.len() {
            if let Ok(entry) = archive.by_index(i) {
                let name = entry.name().to_string();
                if name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml") {
                    sheets.push(name);
                }
            }
        }
        sheets.sort_by(|a, b| natural_part_number(a).cmp(&natural_part_number(b)));

        let mut out = String::new();
        for (idx, sheet_name) in sheets.iter().enumerate() {
            if out.len() >= OOXML_EXTRACTED_TEXT_CAP {
                break;
            }
            let Some(xml) = read_zip_entry_bounded(&mut archive, sheet_name, &mut xml_budget)
            else {
                continue;
            };
            let remaining = OOXML_EXTRACTED_TEXT_CAP.saturating_sub(out.len());
            let table = parse_xlsx_sheet_bounded(&xml, &shared_strings, remaining);
            if !table.trim().is_empty() {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                if sheets.len() > 1 {
                    out.push_str(&format!("[Sheet {}]\n", idx + 1));
                }
                out.push_str(table.trim());
            }
        }
        if out.trim().is_empty() {
            return Err("表格未包含可提取文本".to_string());
        }
        return Ok(out);
    }

    let mut targets: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name().to_string();
            let matches = match ext {
                "docx" => {
                    name == "word/document.xml"
                        || name.starts_with("word/header")
                        || name.starts_with("word/footer")
                }
                "pptx" => name.starts_with("ppt/slides/slide") && name.ends_with(".xml"),
                _ => false,
            };
            if matches {
                targets.push(name);
            }
        }
    }
    targets.sort_by(|a, b| natural_part_number(a).cmp(&natural_part_number(b)));

    let mut out = String::new();
    for entry_name in targets {
        if out.len() >= OOXML_EXTRACTED_TEXT_CAP {
            break;
        }
        let Some(xml) = read_zip_entry_bounded(&mut archive, &entry_name, &mut xml_budget) else {
            continue;
        };
        let remaining = OOXML_EXTRACTED_TEXT_CAP.saturating_sub(out.len());
        let extracted = extract_xml_text_nodes_bounded(&xml, remaining);
        if !extracted.trim().is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(extracted.trim());
        }
    }
    if out.trim().is_empty() {
        return Err("文档未包含可提取文本".to_string());
    }
    Ok(out)
}

fn decode_xml_entity(raw: &str) -> String {
    match raw {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        other => {
            if let Some(hex) = other
                .strip_prefix("#x")
                .or_else(|| other.strip_prefix("#X"))
                && let Ok(code) = u32::from_str_radix(hex, 16)
                && let Some(ch) = char::from_u32(code)
            {
                return ch.to_string();
            }
            if let Some(dec) = other.strip_prefix('#')
                && let Ok(code) = dec.parse::<u32>()
                && let Some(ch) = char::from_u32(code)
            {
                return ch.to_string();
            }
            format!("&{other};")
        }
    }
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut strings = Vec::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut current = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                if local.as_ref() == "si" {
                    in_si = true;
                    current.clear();
                } else if in_si && local.as_ref() == "t" {
                    in_t = true;
                }
            }
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "si" {
                    strings.push(String::new());
                }
            }
            Ok(Event::Text(e)) if in_t => {
                current.push_str(e.as_ref());
            }
            Ok(Event::CData(e)) if in_t => {
                current.push_str(e.as_ref());
            }
            Ok(Event::GeneralRef(e)) if in_t => {
                current.push_str(&decode_xml_entity(e.as_ref()));
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                if local.as_ref() == "t" {
                    in_t = false;
                } else if local.as_ref() == "si" && in_si {
                    strings.push(std::mem::take(&mut current));
                    in_si = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    strings
}

fn push_capped(dst: &mut String, src: &str, max_bytes: usize) -> bool {
    let remaining = max_bytes.saturating_sub(dst.len());
    if remaining == 0 {
        return true;
    }
    if src.len() <= remaining {
        dst.push_str(src);
        dst.len() >= max_bytes
    } else {
        let (clipped, _) = clip_utf8(src, remaining);
        dst.push_str(&clipped);
        true
    }
}

#[cfg(test)]
fn parse_xlsx_sheet(xml: &str, shared_strings: &[String]) -> String {
    parse_xlsx_sheet_bounded(xml, shared_strings, OOXML_EXTRACTED_TEXT_CAP)
}

fn parse_xlsx_sheet_bounded(xml: &str, shared_strings: &[String], max_bytes: usize) -> String {
    let mut reader = Reader::from_str(xml);
    let mut out = String::new();
    let mut row_cells: Vec<String> = Vec::new();
    let mut row_bytes: usize = 0;
    let mut cell_is_shared = false;
    let mut cell_text = String::new();
    let mut in_value = false;
    let mut buf = Vec::new();

    loop {
        if out.len() >= max_bytes {
            break;
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "row" => {
                        row_cells.clear();
                        row_bytes = 0;
                    }
                    "c" => {
                        cell_text.clear();
                        cell_is_shared = e
                            .attributes()
                            .flatten()
                            .any(|attr| attr.key.as_ref() == "t" && attr.value.as_ref() == "s");
                    }
                    "v" | "t" => in_value = true,
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_value => {
                let rem = max_bytes.saturating_sub(out.len().saturating_add(row_bytes));
                let _ = push_capped(&mut cell_text, e.as_ref(), rem.max(64));
            }
            Ok(Event::CData(e)) if in_value => {
                let rem = max_bytes.saturating_sub(out.len().saturating_add(row_bytes));
                let _ = push_capped(&mut cell_text, e.as_ref(), rem.max(64));
            }
            Ok(Event::GeneralRef(e)) if in_value => {
                let rem = max_bytes.saturating_sub(out.len().saturating_add(row_bytes));
                let _ = push_capped(&mut cell_text, &decode_xml_entity(e.as_ref()), rem.max(64));
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "v" | "t" => in_value = false,
                    "c" => {
                        let rem = max_bytes.saturating_sub(out.len().saturating_add(row_bytes));
                        let resolved = if cell_is_shared {
                            let s = cell_text
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|idx| shared_strings.get(idx))
                                .map(String::as_str)
                                .unwrap_or(cell_text.as_str());
                            let (clipped, _) = clip_utf8(s, rem);
                            clipped
                        } else {
                            let (clipped, _) = clip_utf8(&cell_text, rem);
                            clipped
                        };
                        row_bytes = row_bytes.saturating_add(resolved.len() + 1);
                        row_cells.push(resolved);
                        cell_text.clear();
                        cell_is_shared = false;
                        if out.len().saturating_add(row_bytes) >= max_bytes {
                            if row_cells.iter().any(|c| !c.trim().is_empty()) {
                                let _ = push_capped(&mut out, &row_cells.join("\t"), max_bytes);
                            }
                            break;
                        }
                    }
                    "row" => {
                        if row_cells.iter().any(|c| !c.trim().is_empty()) {
                            let hit_cap = push_capped(&mut out, &row_cells.join("\t"), max_bytes);
                            if !hit_cap {
                                let _ = push_capped(&mut out, "\n", max_bytes);
                            }
                        }
                        row_cells.clear();
                        row_bytes = 0;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

#[cfg(test)]
fn extract_xml_text_nodes(xml: &str) -> String {
    extract_xml_text_nodes_bounded(xml, OOXML_EXTRACTED_TEXT_CAP)
}

fn extract_xml_text_nodes_bounded(xml: &str, max_bytes: usize) -> String {
    let mut reader = Reader::from_str(xml);
    let mut out = String::new();
    let mut buf = Vec::new();
    loop {
        if out.len() >= max_bytes {
            break;
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Text(e)) => {
                let s: &str = e.as_ref();
                if !s.is_empty() && push_capped(&mut out, s, max_bytes) {
                    break;
                }
            }
            Ok(Event::CData(e)) => {
                if push_capped(&mut out, e.as_ref(), max_bytes) {
                    break;
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if push_capped(&mut out, &decode_xml_entity(e.as_ref()), max_bytes) {
                    break;
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local: &str = name.as_ref();
                if local.ends_with(":p")
                    || local == "p"
                    || local.ends_with(":tr")
                    || local == "row"
                    || local == "si"
                {
                    if push_capped(&mut out, "\n", max_bytes) {
                        break;
                    }
                } else if (local.ends_with(":tc") || local == "c")
                    && push_capped(&mut out, "\t", max_bytes)
                {
                    break;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_png_and_encodes_base64() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        assert_eq!(sniff_image_mime(&png), Some("image/png"));
        assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn clips_multibyte_utf8_cleanly() {
        let text = "你好世界LMcode";
        let (clipped, truncated) = clip_utf8(text, 7);
        assert!(truncated);
        assert_eq!(clipped, "你好");
    }

    #[test]
    fn extracts_paragraph_text_and_decodes_xml_entities() {
        let xml = r#"<w:document><w:body><w:p><w:r><w:t>A &amp; B &lt; C</w:t></w:r></w:p><w:p><w:r><w:t>第二段 &#x4E2D;</w:t></w:r></w:p></w:body></w:document>"#;
        let text = extract_xml_text_nodes(xml);
        assert_eq!(text.trim(), "A & B < C\n第二段 中");
    }

    #[test]
    fn resolves_xlsx_shared_strings_into_cells() {
        let shared = r#"<sst><si><t>项目 &amp; 名称</t></si><si><t>预算</t></si></sst>"#;
        let sheet = r#"<worksheet><sheetData><row><c t="s"><v>0</v></c><c t="s"><v>1</v></c></row><row><c t="s"><v>0</v></c><c><v>42</v></c></row></sheetData></worksheet>"#;
        let table = parse_xlsx_sheet(sheet, &parse_xlsx_shared_strings(shared));
        assert_eq!(table.trim(), "项目 & 名称\t预算\n项目 & 名称\t42");
    }

    #[test]
    fn xlsx_empty_shared_string_element_preserves_subsequent_indices() {
        let shared = r#"<sst><si><t>A</t></si><si/><si><t>C</t></si></sst>"#;
        let strings = parse_xlsx_shared_strings(shared);
        assert_eq!(strings, vec!["A", "", "C"]);
        let sheet = r#"<worksheet><sheetData><row><c t="s"><v>0</v></c><c t="s"><v>1</v></c><c t="s"><v>2</v></c></row></sheetData></worksheet>"#;
        let table = parse_xlsx_sheet(sheet, &strings);
        assert_eq!(table.trim(), "A\t\tC");
    }

    #[test]
    fn xlsx_shared_string_bomb_is_hard_capped_during_parsing() {
        let huge_str = "A".repeat(32_768);
        let shared = vec![huge_str];
        let mut sheet = String::from("<worksheet><sheetData>");
        for _ in 0..200 {
            sheet.push_str(r#"<row><c t="s"><v>0</v></c></row>"#);
        }
        sheet.push_str("</sheetData></worksheet>");
        let out = parse_xlsx_sheet_bounded(&sheet, &shared, 4096);
        assert!(
            out.len() <= 4096,
            "output must never exceed max_bytes (got {})",
            out.len()
        );
        assert!(!out.is_empty());
    }

    #[test]
    fn corrupt_pdf_returns_error_instead_of_panicking() {
        let err =
            extract_pdf_text_safe(b"%PDF-1.7\n\x00\xffcorrupt-body", "broken.pdf").unwrap_err();
        assert!(err.contains("broken.pdf"), "{err}");
    }

    #[test]
    fn attachment_blocks_round_trip_with_embedded_closing_tags_and_special_names() {
        let att = PendingAttachment {
            id: "1".to_string(),
            name: "a\"b>c.rs".to_string(),
            path: Some(PathBuf::from("/tmp/a\"b>c.rs")),
            size_bytes: 42,
            kind: AttachmentKind::Text {
                content: "let tag = \"</attached_file>\";\nfn main() {}".to_string(),
                truncated: false,
            },
        };
        let (composed, images) = compose_prompt_with_attachments("请审查这个文件", &[att]);
        assert!(images.is_empty());
        let (labels, body) = extract_attachment_blocks(&composed);
        assert_eq!(labels, vec!["a\"b>c.rs"]);
        assert_eq!(body, "请审查这个文件");
    }
}
