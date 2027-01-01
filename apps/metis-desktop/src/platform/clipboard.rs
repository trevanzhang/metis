//! Raw clipboard snapshotting with image-first priority.
//!
//! GPUI's built-in clipboard reader only exposes text, drag-and-drop file
//! lists as a newline string, and a few registered image formats. The desktop
//! composer needs the full Windows priority order instead:
//!
//! 1. bitmap pixels / registered PNG-JFIF-GIF / HTML `data:image` payloads,
//! 2. copied files from Explorer (`CF_HDROP`; the caller probes which paths
//!    are images and falls back to pasting plain paths as text),
//! 3. plain text (including raw paths and URLs typed/copied as text).
//!
//! The UI thread only records the clipboard sequence number and schedules a
//! background snapshot. The snapshot opens the clipboard once, validates the
//! sequence number so it still represents what the user pasted, caps every
//! `GlobalSize` before allocating/copying, and copies owned bytes while the
//! clipboard is still open. File reads, base64/HTML parsing, and image
//! decoding also stay off the UI thread.

use std::path::PathBuf;

use metis_core::contracts::MAX_IMAGE_ATTACHMENT_BYTES;

/// Upper bound for any single clipboard image format payload (PNG/registered
/// encoders/DIB). Matches the attachment limit so an oversized clipboard image
/// is rejected before locking or copying it.
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = MAX_IMAGE_ATTACHMENT_BYTES;
/// CF_HTML can carry a base64 data URI of a full-size image; bound it so a
/// hostile/large clipboard HTML payload is rejected before copying.
pub const MAX_CLIPBOARD_HTML_BYTES: usize = 16 * 1024 * 1024;
/// Bound on plain Unicode clipboard text copied into the composer.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// One raw image candidate read from the clipboard before decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardImageData {
    Png(Vec<u8>),
    Jpeg(Vec<u8>),
    Gif(Vec<u8>),
    WebP(Vec<u8>),
    /// Windows device-independent bitmap (`CF_DIB` / `CF_DIBV5`).
    Dib(Vec<u8>),
    /// Existing encoded bytes of unknown format, sniffed by the decoder.
    Encoded(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    Images(Vec<ClipboardImageData>),
    Files(Vec<PathBuf>),
    Text(String),
    /// The clipboard changed after the paste shortcut was captured.
    Changed,
    /// A clipboard format exceeded its hard read cap before copying.
    TooLarge,
    Empty,
}

/// Cheap UI-thread snapshot token. On Windows this is
/// `GetClipboardSequenceNumber`; elsewhere it is `0` (no native clipboard
/// snapshot is available and the caller falls back to GPUI's reader).
pub fn clipboard_sequence_number() -> u32 {
    #[cfg(target_os = "windows")]
    {
        windows_clipboard::sequence_number()
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

/// Read a synchronous bounded snapshot in the image-first priority order.
/// Never panics; unavailable formats yield `Empty`. Prefer
/// [`read_clipboard_payload_if_sequence`] from a background task so the UI
/// thread never copies clipboard payload bytes.
pub fn read_clipboard_payload() -> ClipboardPayload {
    read_clipboard_payload_if_sequence(None)
}

/// Read a snapshot in a background task, validating that the clipboard still
/// matches `expected_sequence` (captured when the user pressed paste) before
/// and after opening it. A mismatch yields [`ClipboardPayload::Changed`].
pub fn read_clipboard_payload_if_sequence(expected_sequence: Option<u32>) -> ClipboardPayload {
    #[cfg(target_os = "windows")]
    {
        windows_clipboard::read_payload(expected_sequence)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = expected_sequence;
        ClipboardPayload::Empty
    }
}

/// Pure bounds check used by the Win32 reader before allocating/copying.
pub fn clipboard_size_within_limit(size: usize, limit: usize) -> bool {
    size > 0 && size <= limit
}

/// Parse the first `data:image/...;base64,...` payload embedded in clipboard
/// HTML. Browsers put the copied image in `HTML Format` alongside (or instead
/// of) a bitmap format.
pub fn extract_html_data_uri_image(html: &str) -> Option<ClipboardImageData> {
    let lower = html.to_ascii_lowercase();
    let marker = "data:image/";
    let start = lower.find(marker)?;
    let header_end = lower[start..].find(";base64,")? + start;
    let mime = &lower[start + "data:".len()..header_end];
    let data_start = header_end + ";base64,".len();
    let bytes = html.as_bytes();
    let mut data_end = data_start;
    while data_end < bytes.len() {
        let b = bytes[data_end];
        if b == b'"' || b == b'\'' || b == b')' || b.is_ascii_whitespace() || b == b'<' || b == b'>'
        {
            break;
        }
        data_end += 1;
    }
    let encoded = &html[data_start..data_end];
    let decoded = decode_base64(encoded)?;
    if decoded.is_empty() {
        return None;
    }
    Some(match mime {
        "image/png" => ClipboardImageData::Png(decoded),
        "image/jpeg" | "image/jpg" => ClipboardImageData::Jpeg(decoded),
        "image/gif" => ClipboardImageData::Gif(decoded),
        "image/webp" => ClipboardImageData::WebP(decoded),
        _ => ClipboardImageData::Encoded(decoded),
    })
}

/// Minimal standard base64 decoder (whitespace tolerated, padding optional).
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() || byte == b'=' {
            continue;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Convert a `CF_DIB` / `CF_DIBV5` payload into a BMP file image so the `image`
/// crate can decode it (including top-down and bitfield variants).
pub fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?) as usize;
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;
    // BI_BITFIELDS (3) with a plain 40-byte header stores 3 masks right after
    // the header; V4/V5 headers embed them in the fixed header.
    let extra_masks = if header_size == 40 && compression == 3 {
        12
    } else {
        0
    };
    let palette_entries = if bit_count <= 8 {
        if clr_used > 0 {
            clr_used
        } else {
            1usize << bit_count
        }
    } else {
        0
    };
    let offset = 14usize
        .checked_add(header_size)?
        .checked_add(extra_masks)?
        .checked_add(palette_entries.checked_mul(4)?)?;
    if offset > 14 + dib.len() {
        return None;
    }
    let file_size = 14u32.checked_add(u32::try_from(dib.len()).ok()?)?;
    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u16.to_le_bytes());
    bmp.extend_from_slice(&0u16.to_le_bytes());
    bmp.extend_from_slice(&(offset as u32).to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

#[cfg(target_os = "windows")]
mod windows_clipboard {
    use super::*;
    use std::time::Duration;
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardSequenceNumber,
        OpenClipboard, RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::core::PCWSTR;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn registered_format(name: &str) -> u32 {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
    }

    pub fn sequence_number() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    enum GlobalRead {
        Ok(Vec<u8>),
        TooLarge,
        Missing,
    }

    /// Read a clipboard global with a hard size check *before* locking or
    /// copying any bytes. `GlobalSize` itself is a metadata call; the copy is
    /// bounded by `limit` and still happens while the clipboard is open so the
    /// returned bytes are an owned snapshot.
    fn read_global(format: u32, limit: usize) -> GlobalRead {
        unsafe {
            let handle = match GetClipboardData(format) {
                Ok(handle) => handle,
                Err(_) => return GlobalRead::Missing,
            };
            if handle.0.is_null() {
                return GlobalRead::Missing;
            }
            let hglobal = HGLOBAL(handle.0);
            let size = GlobalSize(hglobal);
            if size > limit {
                return GlobalRead::TooLarge;
            }
            if size == 0 {
                return GlobalRead::Ok(Vec::new());
            }
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                return GlobalRead::Missing;
            }
            let bytes = if clipboard_size_within_limit(size, limit) {
                Some(std::slice::from_raw_parts(ptr as *const u8, size).to_vec())
            } else {
                None
            };
            let _ = GlobalUnlock(hglobal);
            match bytes {
                Some(bytes) => GlobalRead::Ok(bytes),
                None => GlobalRead::TooLarge,
            }
        }
    }

    fn read_unicode_text() -> GlobalRead {
        let bytes = match read_global(u32::from(CF_UNICODETEXT.0), MAX_CLIPBOARD_TEXT_BYTES) {
            GlobalRead::Ok(bytes) => bytes,
            GlobalRead::TooLarge => return GlobalRead::TooLarge,
            GlobalRead::Missing => return GlobalRead::Missing,
        };
        let mut units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        while units.last() == Some(&0) {
            units.pop();
        }
        if units.is_empty() {
            return GlobalRead::Missing;
        }
        GlobalRead::Ok(String::from_utf16_lossy(&units).into_bytes())
    }

    fn read_text() -> Result<Option<String>, ()> {
        match read_unicode_text() {
            GlobalRead::Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
            GlobalRead::TooLarge => Err(()),
            GlobalRead::Missing => Ok(None),
        }
    }

    fn read_files() -> Option<Vec<PathBuf>> {
        unsafe {
            let handle = GetClipboardData(u32::from(CF_HDROP.0)).ok()?;
            if handle.0.is_null() {
                return None;
            }
            let hdrop = HDROP(handle.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            if count == 0 {
                return None;
            }
            let mut paths = Vec::with_capacity(count as usize);
            for index in 0..count {
                let len = DragQueryFileW(hdrop, index, None);
                if len == 0 {
                    continue;
                }
                let mut buffer = vec![0u16; len as usize + 1];
                let written = DragQueryFileW(hdrop, index, Some(&mut buffer));
                if written == 0 {
                    continue;
                }
                buffer.truncate(written as usize);
                paths.push(PathBuf::from(String::from_utf16_lossy(&buffer)));
            }
            (!paths.is_empty()).then_some(paths)
        }
    }

    fn read_html_format(format: u32) -> Option<String> {
        let bytes = match read_global(format, MAX_CLIPBOARD_HTML_BYTES) {
            GlobalRead::Ok(bytes) => bytes,
            GlobalRead::TooLarge | GlobalRead::Missing => return None,
        };
        // CF_HTML is a UTF-8 byte stream with a byte-offset header.
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let lower = text.to_ascii_lowercase();
        let start = lower
            .find("startfragment:")
            .and_then(|idx| {
                let rest = &lower[idx + "startfragment:".len()..];
                let end = rest.find("\r\n").or_else(|| rest.find('\n'))?;
                rest[..end].trim().parse::<usize>().ok()
            })
            .unwrap_or(0);
        text.get(start..).map(str::to_string)
    }

    pub fn read_payload(expected_sequence: Option<u32>) -> ClipboardPayload {
        if let Some(expected) = expected_sequence
            && sequence_number() != expected
        {
            return ClipboardPayload::Changed;
        }
        let mut opened = false;
        for attempt in 0..4 {
            unsafe {
                if OpenClipboard(None).is_ok() {
                    opened = true;
                    break;
                }
            }
            if attempt < 3 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if !opened {
            return ClipboardPayload::Empty;
        }
        let _guard = ClipboardGuard;
        if let Some(expected) = expected_sequence
            && sequence_number() != expected
        {
            return ClipboardPayload::Changed;
        }

        let png_format = registered_format("PNG");
        let image_png_format = registered_format("image/png");
        let jfif_format = registered_format("JFIF");
        let gif_format = registered_format("GIF");
        let webp_format = registered_format("WebP");
        let html_format = registered_format("HTML Format");

        // Enumerate formats so we only fetch what is actually present.
        let mut available: Vec<u32> = Vec::new();
        unsafe {
            let mut format = EnumClipboardFormats(0);
            while format != 0 {
                available.push(format);
                format = EnumClipboardFormats(format);
            }
        }
        let has = |format: u32| available.contains(&format);

        let mut images: Vec<ClipboardImageData> = Vec::new();
        let mut image_too_large = false;

        fn take_image(read: GlobalRead, too_large: &mut bool) -> Option<Vec<u8>> {
            match read {
                GlobalRead::Ok(bytes) if !bytes.is_empty() => Some(bytes),
                GlobalRead::TooLarge => {
                    *too_large = true;
                    None
                }
                _ => None,
            }
        }

        if png_format != 0
            && has(png_format)
            && let Some(bytes) = take_image(
                read_global(png_format, MAX_CLIPBOARD_IMAGE_BYTES),
                &mut image_too_large,
            )
        {
            images.push(ClipboardImageData::Png(bytes));
        }
        if images.is_empty()
            && image_png_format != 0
            && has(image_png_format)
            && let Some(bytes) = take_image(
                read_global(image_png_format, MAX_CLIPBOARD_IMAGE_BYTES),
                &mut image_too_large,
            )
        {
            images.push(ClipboardImageData::Png(bytes));
        }
        if images.is_empty() {
            let dibv5 = u32::from(CF_DIBV5.0);
            let dib = u32::from(CF_DIB.0);
            if has(dibv5)
                && let Some(bytes) = take_image(
                    read_global(dibv5, MAX_CLIPBOARD_IMAGE_BYTES),
                    &mut image_too_large,
                )
                && bytes.len() >= 40
            {
                images.push(ClipboardImageData::Dib(bytes));
            } else if has(dib)
                && let Some(bytes) = take_image(
                    read_global(dib, MAX_CLIPBOARD_IMAGE_BYTES),
                    &mut image_too_large,
                )
                && bytes.len() >= 40
            {
                images.push(ClipboardImageData::Dib(bytes));
            }
        }
        if images.is_empty() {
            for (format, kind) in [
                (
                    jfif_format,
                    ClipboardImageData::Jpeg as fn(Vec<u8>) -> ClipboardImageData,
                ),
                (gif_format, ClipboardImageData::Gif),
                (webp_format, ClipboardImageData::WebP),
            ] {
                if format != 0
                    && has(format)
                    && let Some(bytes) = take_image(
                        read_global(format, MAX_CLIPBOARD_IMAGE_BYTES),
                        &mut image_too_large,
                    )
                {
                    images.push(kind(bytes));
                    break;
                }
            }
        }

        if !images.is_empty() {
            return ClipboardPayload::Images(images);
        }
        if image_too_large {
            return ClipboardPayload::TooLarge;
        }

        let files = if has(u32::from(CF_HDROP.0)) {
            read_files()
        } else {
            None
        };
        if let Some(files) = files
            && !files.is_empty()
        {
            return ClipboardPayload::Files(files);
        }
        if html_format != 0
            && has(html_format)
            && let Some(html) = read_html_format(html_format)
            && let Some(image) = extract_html_data_uri_image(&html)
        {
            return ClipboardPayload::Images(vec![image]);
        }
        if has(u32::from(CF_UNICODETEXT.0)) {
            match read_text() {
                Ok(Some(text)) if !text.is_empty() => return ClipboardPayload::Text(text),
                Err(()) => return ClipboardPayload::TooLarge,
                _ => {}
            }
        }
        ClipboardPayload::Empty
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_base64_png_data_uri_from_html() {
        let html = r#"<html><body><img src="data:image/png;base64,iVBORw0KGgo="></body></html>"#;
        let image = extract_html_data_uri_image(html).unwrap();
        assert!(matches!(image, ClipboardImageData::Png(bytes) if bytes == b"\x89PNG\r\n\x1a\n"));
        assert!(extract_html_data_uri_image("<p>no image</p>").is_none());
    }

    #[test]
    fn dib_to_bmp_rejects_truncated_payloads() {
        assert!(dib_to_bmp(&[0u8; 10]).is_none());
        assert!(dib_to_bmp(&[0xffu8; 40]).is_none());
    }

    #[test]
    fn dib_to_bmp_builds_header_for_32_bit_dib() {
        let mut dib = vec![0u8; 40 + 16];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[20..24].copy_from_slice(&16u32.to_le_bytes());
        let bmp = dib_to_bmp(&dib).unwrap();
        assert_eq!(&bmp[0..2], b"BM");
        let offset = u32::from_le_bytes(bmp[10..14].try_into().unwrap());
        assert_eq!(offset as usize, 14 + 40);
        assert_eq!(bmp.len(), 14 + dib.len());
    }

    #[test]
    fn base64_decoder_handles_padding_and_whitespace() {
        assert_eq!(decode_base64("aGVs bG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("YQ==").unwrap(), b"a");
        assert!(decode_base64("!!").is_none());
    }

    #[test]
    fn clipboard_size_limit_rejects_empty_and_oversized_before_copy() {
        assert!(!clipboard_size_within_limit(0, 16));
        assert!(clipboard_size_within_limit(1, 16));
        assert!(clipboard_size_within_limit(16, 16));
        assert!(!clipboard_size_within_limit(17, 16));
        assert!(clipboard_size_within_limit(
            MAX_CLIPBOARD_IMAGE_BYTES,
            MAX_CLIPBOARD_IMAGE_BYTES
        ));
        assert!(!clipboard_size_within_limit(
            MAX_CLIPBOARD_IMAGE_BYTES + 1,
            MAX_CLIPBOARD_IMAGE_BYTES
        ));
    }
}
