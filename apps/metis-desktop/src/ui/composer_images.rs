//! Composer image draft state plus clipboard/file image decoding.
//!
//! Decoding, thickness checks and preview downscaling run off the GPUI main
//! thread; this module only holds pure helpers and the main-thread draft
//! state. Preview pixel buffers are BGRA (GPUI `RenderImage` order) and are
//! capped at [`PREVIEW_MAX_SIDE`] so large photos never blow up UI memory.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use gpui::RenderImage;
use image::{DynamicImage, ImageFormat, ImageReader, RgbaImage};
use metis_core::contracts::{
    ImageAttachment, ImageReference, MAX_IMAGE_ATTACHMENT_BYTES, MAX_IMAGE_ATTACHMENTS,
};

use crate::platform::clipboard::{ClipboardImageData, ClipboardPayload, dib_to_bmp};

pub const MAX_IMAGE_SIDE: u32 = 12_000;
pub const MAX_IMAGE_PIXELS: u64 = 24_000_000;
pub const PREVIEW_MAX_SIDE: u32 = 1024;
pub const THUMB_SIZE: f32 = 56.0;

/// A fully decoded clipboard/file image ready to be inserted into the draft.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    /// Encoded bytes persisted with the attachment and sent to the model.
    pub bytes: Vec<u8>,
    pub preview_width: u32,
    pub preview_height: u32,
    /// BGRA pixels of the downscaled preview.
    pub preview_bgra: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct PreparedClipboard {
    pub images: Vec<DecodedImage>,
    /// Plain text to paste when the clipboard was not an image (or Explorer
    /// copied non-image files/paths).
    pub text: Option<String>,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// The clipboard changed between the paste shortcut and the background
    /// snapshot, so the stale paste was dropped instead of pasting new data.
    pub clipboard_changed: bool,
}

impl PreparedClipboard {
    pub fn is_empty(&self) -> bool {
        self.images.is_empty() && self.text.as_deref().is_none_or(str::is_empty)
    }
}

/// Decode raw clipboard payload off the UI thread.
pub fn prepare_clipboard_payload(payload: ClipboardPayload, slots: usize) -> PreparedClipboard {
    let mut prepared = PreparedClipboard::default();
    match payload {
        ClipboardPayload::Images(images) => {
            for data in images {
                if prepared.images.len() >= slots {
                    prepared.skipped += 1;
                    continue;
                }
                match decode_clipboard_image(&data) {
                    Ok(image) => prepared.images.push(image),
                    Err(error) => prepared.errors.push(error),
                }
            }
        }
        ClipboardPayload::Files(paths) => {
            let mut non_image_paths: Vec<String> = Vec::new();
            for path in paths {
                if prepared.images.len() >= slots {
                    prepared.skipped += 1;
                    continue;
                }
                match read_image_file(&path) {
                    Ok(Some(image)) => prepared.images.push(image),
                    Ok(None) => non_image_paths.push(path.to_string_lossy().into_owned()),
                    Err(error) => {
                        prepared.errors.push(error);
                        non_image_paths.push(path.to_string_lossy().into_owned());
                    }
                }
            }
            if prepared.images.is_empty() && !non_image_paths.is_empty() {
                prepared.text = Some(non_image_paths.join("\n"));
            }
        }
        ClipboardPayload::Text(text) => {
            if !text.is_empty() {
                prepared.text = Some(text);
            }
        }
        ClipboardPayload::Changed => {
            prepared.clipboard_changed = true;
        }
        ClipboardPayload::TooLarge => {
            prepared.errors.push(format!(
                "剪贴板图片过大（单张上限 {} MB）",
                MAX_IMAGE_ATTACHMENT_BYTES / (1024 * 1024)
            ));
        }
        ClipboardPayload::Empty => {}
    }
    prepared
}

/// Decode one clipboard image candidate.
pub fn decode_clipboard_image(data: &ClipboardImageData) -> Result<DecodedImage, String> {
    match data {
        ClipboardImageData::Dib(dib) => {
            let bmp = dib_to_bmp(dib).ok_or_else(|| "剪贴板位图格式无效".to_string())?;
            decode_encoded(&bmp, Some(ImageFormat::Bmp))
        }
        ClipboardImageData::Png(bytes) => decode_encoded(bytes, Some(ImageFormat::Png)),
        ClipboardImageData::Jpeg(bytes) => decode_encoded(bytes, Some(ImageFormat::Jpeg)),
        ClipboardImageData::Gif(bytes) => decode_encoded(bytes, Some(ImageFormat::Gif)),
        ClipboardImageData::WebP(bytes) => decode_encoded(bytes, Some(ImageFormat::WebP)),
        ClipboardImageData::Encoded(bytes) => decode_encoded(bytes, None),
    }
}

/// Decode a file chosen from Explorer clipboard. Returns `Ok(None)` when the
/// file is not an image (so the caller can paste its path as text), and
/// `Err` for a real image that is too large/corrupt.
pub fn read_image_file(path: &Path) -> Result<Option<DecodedImage>, String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(None),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    if metadata.len() > MAX_IMAGE_ATTACHMENT_BYTES as u64 {
        let lower = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase());
        let looks_image = matches!(
            lower.as_deref(),
            Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
        );
        if looks_image {
            return Err(format!("图片过大：{}", path.display()));
        }
        return Ok(None);
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(None),
    };
    let format = match image::guess_format(&bytes) {
        Ok(format) => format,
        Err(_) => return Ok(None),
    };
    if !matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
    ) {
        return Ok(None);
    }
    decode_encoded(&bytes, Some(format)).map(Some)
}

/// Decode stored attachment bytes for history/restored-draft previews.
pub fn decode_attachment_preview(bytes: &[u8]) -> Result<DecodedImage, String> {
    decode_encoded(bytes, None)
}

fn decode_encoded(bytes: &[u8], format_hint: Option<ImageFormat>) -> Result<DecodedImage, String> {
    if bytes.is_empty() {
        return Err("图片内容为空".to_string());
    }
    if bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
        return Err(format!(
            "单张图片不能超过 {} MB",
            MAX_IMAGE_ATTACHMENT_BYTES / (1024 * 1024)
        ));
    }
    let reader = match format_hint {
        Some(format) => ImageReader::with_format(std::io::Cursor::new(bytes), format),
        None => ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|_| "无法识别图片格式".to_string())?,
    };
    let format = reader
        .format()
        .ok_or_else(|| "无法识别图片格式".to_string())?;
    if !matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
    ) {
        return Err("不支持的图片格式".to_string());
    }
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| format!("无法读取图片尺寸：{error}"))?;
    validate_dimensions(width, height)?;
    let decoded = ImageReader::with_format(std::io::Cursor::new(bytes), format)
        .decode()
        .map_err(|error| format!("无法解码图片：{error}"))?;
    let (width, height) = (decoded.width(), decoded.height());
    validate_dimensions(width, height)?;
    let rgba = decoded.to_rgba8();

    let (mime_type, stored_bytes) = if matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        let mime = match format {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Gif => "image/gif",
            ImageFormat::WebP => "image/webp",
            _ => unreachable!(),
        };
        (mime.to_string(), bytes.to_vec())
    } else {
        // DIB/BMP payloads are normalized to PNG so the persisted attachment
        // and the model request always use a wire-supported format.
        let mut encoded = Vec::new();
        DynamicImage::ImageRgba8(rgba.clone())
            .write_to(&mut std::io::Cursor::new(&mut encoded), ImageFormat::Png)
            .map_err(|error| format!("无法编码图片：{error}"))?;
        if encoded.len() > MAX_IMAGE_ATTACHMENT_BYTES {
            return Err(format!(
                "单张图片不能超过 {} MB",
                MAX_IMAGE_ATTACHMENT_BYTES / (1024 * 1024)
            ));
        }
        ("image/png".to_string(), encoded)
    };

    let (preview_width, preview_height, preview_bgra) = downscaled_preview_bgra(rgba);
    Ok(DecodedImage {
        mime_type,
        width,
        height,
        bytes: stored_bytes,
        preview_width,
        preview_height,
        preview_bgra,
    })
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("图片尺寸无效".to_string());
    }
    if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        return Err(format!("图片尺寸过大（最大边长 {MAX_IMAGE_SIDE} 像素）"));
    }
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err("图片像素总数过大".to_string());
    }
    Ok(())
}

fn downscaled_preview_bgra(rgba: RgbaImage) -> (u32, u32, Vec<u8>) {
    let (width, height) = (rgba.width(), rgba.height());
    let long_side = width.max(height);
    let preview = if long_side > PREVIEW_MAX_SIDE {
        let scale = f64::from(PREVIEW_MAX_SIDE) / f64::from(long_side);
        let target_w = (f64::from(width) * scale).round().max(1.0) as u32;
        let target_h = (f64::from(height) * scale).round().max(1.0) as u32;
        DynamicImage::ImageRgba8(rgba).resize_exact(
            target_w,
            target_h,
            image::imageops::FilterType::Triangle,
        )
    } else {
        DynamicImage::ImageRgba8(rgba)
    };
    let mut preview = preview.into_rgba8();
    let (preview_width, preview_height) = (preview.width(), preview.height());
    // GPUI RenderImage expects BGRA pixel order.
    for pixel in preview.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    (preview_width, preview_height, preview.into_raw())
}

/// Convert a BGRA buffer into a GPUI `RenderImage`.
pub fn render_image_from_bgra(
    width: u32,
    height: u32,
    mut bgra: Vec<u8>,
) -> Option<Arc<RenderImage>> {
    if width == 0 || height == 0 || bgra.len() != (width as usize) * (height as usize) * 4 {
        return None;
    }
    bgra.shrink_to_fit();
    let frame = image::RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(frame)])))
}

/// One paste waiting for its background clipboard snapshot/decode. Operations
/// are applied strictly in paste order; the anchor lives in the composer's
/// `InputState` and keeps the original insertion point stable across typing
/// and cursor movement.
#[derive(Debug)]
pub struct PendingPaste {
    pub id: String,
    pub prepared: Option<PreparedClipboard>,
}

/// Main-thread composer image draft state.
#[derive(Default)]
pub struct ComposerState {
    pub expanded: bool,
    pub importing: bool,
    pub errors: Vec<String>,
    pub items: Vec<DraftImage>,
    /// Next ordinal to assign; starts at 1 and is monotonic within a draft so
    /// removed image numbers are never reused.
    pub next_number: u32,
    pub previews: HashMap<String, Arc<RenderImage>>,
    pub preview_open: Option<String>,
    pub pending_pastes: VecDeque<PendingPaste>,
    /// Bumped on session switch/send/restore so late async decodes are dropped.
    pub generation: u64,
}

#[derive(Clone)]
pub struct DraftImage {
    pub source: Option<metis_core::FileSource>,
    pub id: String,
    pub number: u32,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub preview: Option<Arc<RenderImage>>,
    /// Whether this image is tied to an inline atomic reference token. Images
    /// restored without a reference (only-image sends) survive token pruning.
    pub tokenized: bool,
}

impl DraftImage {
    pub fn label(&self) -> String {
        match &self.source {
            Some(metis_core::FileSource::External(name)) => name.clone(),
            Some(metis_core::FileSource::Workspace { relative, .. }) => format!("@{relative}"),
            None => format!("#图片{}", self.number),
        }
    }
}

impl ComposerState {
    pub fn new() -> Self {
        Self {
            next_number: 1,
            ..Self::default()
        }
    }

    pub fn reset(&mut self) {
        self.items.clear();
        self.expanded = false;
        self.importing = false;
        self.errors.clear();
        self.previews.clear();
        self.preview_open = None;
        self.next_number = 1;
        // Dropping pending operations settles every in-flight paste at once;
        // a late background completion finds no matching id and is ignored.
        self.pending_pastes.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn pending_loads(&self) -> usize {
        self.pending_pastes.len()
    }

    pub fn queue_pending_paste(&mut self, id: String) {
        self.pending_pastes
            .push_back(PendingPaste { id, prepared: None });
    }

    /// Complete a background paste. Returns `false` when the operation was
    /// already settled (cancelled by an edit or cleared by a composer reset).
    pub fn complete_pending_paste(&mut self, id: &str, prepared: PreparedClipboard) -> bool {
        let Some(operation) = self
            .pending_pastes
            .iter_mut()
            .find(|operation| operation.id == id)
        else {
            return false;
        };
        operation.prepared = Some(prepared);
        true
    }

    /// Drop a pending paste without applying it (epoch/generation mismatch or
    /// view teardown), settling its pending load.
    pub fn drop_pending_paste(&mut self, id: &str) -> bool {
        let before = self.pending_pastes.len();
        self.pending_pastes.retain(|operation| operation.id != id);
        self.pending_pastes.len() != before
    }

    /// Drop pending pastes whose insertion anchor was deleted by the user.
    pub fn retain_pending_anchors(&mut self, live_anchors: &HashSet<String>) {
        self.pending_pastes
            .retain(|operation| live_anchors.contains(&operation.id));
    }

    /// Take the oldest ready paste. Stops at the first paste still decoding
    /// (or with a cancelled anchor) so numbering and placement always follow
    /// paste order, never decode completion order.
    pub fn take_next_ready_paste(&mut self) -> Option<(String, PreparedClipboard)> {
        let ready = self.pending_pastes.front()?.prepared.is_some();
        if !ready {
            return None;
        }
        let operation = self.pending_pastes.pop_front()?;
        operation.prepared.map(|prepared| (operation.id, prepared))
    }

    pub fn clear_preview(&mut self) {
        self.preview_open = None;
    }

    pub fn slots_available(&self) -> usize {
        let image_slots = MAX_IMAGE_ATTACHMENTS.saturating_sub(
            self.items
                .iter()
                .filter(|item| item.mime_type.starts_with("image/"))
                .count(),
        );
        image_slots.min(metis_core::MAX_FILES.saturating_sub(self.items.len()))
    }

    pub fn alloc_number(&mut self) -> u32 {
        let number = self.next_number.max(1);
        self.next_number = number.saturating_add(1);
        number
    }

    /// Restore draft attachments (e.g. session switch or failed send). The
    /// counter is kept monotonic even if the persisted value is stale.
    pub fn restore(&mut self, attachments: &[ImageAttachment], next_number: u32) {
        self.reset();
        let mut max_number = 0u32;
        for attachment in attachments {
            max_number = max_number.max(attachment.number);
            self.items.push(DraftImage {
                source: attachment.source.clone(),
                id: attachment.id.clone(),
                number: attachment.number,
                mime_type: attachment.mime_type.clone(),
                width: attachment.width,
                height: attachment.height,
                bytes: attachment.bytes.clone(),
                preview: None,
                tokenized: attachment.reference.is_some(),
            });
        }
        self.next_number = next_number.max(max_number.saturating_add(1)).max(1);
    }

    pub fn insert_decoded(&mut self, id: String, decoded: DecodedImage) -> Option<u32> {
        if self.slots_available() == 0 {
            return None;
        }
        let number = self.alloc_number();
        let preview = render_image_from_bgra(
            decoded.preview_width,
            decoded.preview_height,
            decoded.preview_bgra,
        );
        let id_for_preview = id.clone();
        if let Some(preview) = preview.clone() {
            self.previews.insert(id_for_preview, preview);
        }
        self.items.push(DraftImage {
            source: None,
            id,
            number,
            mime_type: decoded.mime_type,
            width: decoded.width,
            height: decoded.height,
            bytes: decoded.bytes,
            preview,
            tokenized: true,
        });
        Some(number)
    }

    pub fn remove(&mut self, id: &str) -> Option<DraftImage> {
        let index = self.items.iter().position(|item| item.id == id)?;
        let removed = self.items.remove(index);
        self.previews.remove(id);
        if self.preview_open.as_deref() == Some(id) {
            self.preview_open = None;
        }
        Some(removed)
    }

    /// Drop draft images whose atomic token no longer exists in the composer.
    /// Returns the removed images so the caller can notice cleanup.
    pub fn retain_tokens(&mut self, token_ids: &HashSet<String>) -> Vec<DraftImage> {
        let mut removed = Vec::new();
        let mut keep = Vec::with_capacity(
            self.items
                .iter()
                .filter(|item| item.mime_type.starts_with("image/"))
                .count(),
        );
        for item in self.items.drain(..) {
            if !item.tokenized || token_ids.contains(&item.id) {
                keep.push(item);
            } else {
                self.previews.remove(&item.id);
                if self.preview_open.as_deref() == Some(item.id.as_str()) {
                    self.preview_open = None;
                }
                removed.push(item);
            }
        }
        self.items = keep;
        removed
    }

    /// Snapshot attachments for saving or sending, pairing each image with
    /// its atomic token byte range when present.
    pub fn attachments_with_ranges(
        &self,
        token_ranges: &HashMap<String, Range<usize>>,
    ) -> Vec<ImageAttachment> {
        self.items
            .iter()
            .map(|item| ImageAttachment {
                source: item.source.clone(),
                id: item.id.clone(),
                number: item.number,
                mime_type: item.mime_type.clone(),
                width: item.width,
                height: item.height,
                bytes: item.bytes.clone(),
                reference: token_ranges.get(&item.id).map(|range| ImageReference {
                    start: range.start,
                    end: range.end,
                }),
            })
            .collect()
    }

    pub fn find(&self, id: &str) -> Option<&DraftImage> {
        self.items.iter().find(|item| item.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = RgbaImage::new(width, height);
        for (x, y, pixel) in rgba.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(rgba)
            .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn sample_dib(width: u32, height: u32) -> Vec<u8> {
        // 32-bit bottom-up BI_RGB DIB with 40-byte BITMAPINFOHEADER.
        let mut dib = vec![0u8; 40 + (width * height * 4) as usize];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&width.to_le_bytes());
        dib[8..12].copy_from_slice(&height.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[20..24].copy_from_slice(&(width * height * 4).to_le_bytes());
        for pixel in dib[40..].chunks_exact_mut(4) {
            pixel.copy_from_slice(&[10, 20, 30, 255]);
        }
        dib
    }

    #[test]
    fn decodes_png_clipboard_and_preserves_bytes() {
        let png = sample_png(4, 3);
        let decoded = decode_clipboard_image(&ClipboardImageData::Png(png.clone())).unwrap();
        assert_eq!(decoded.mime_type, "image/png");
        assert_eq!((decoded.width, decoded.height), (4, 3));
        assert_eq!(decoded.bytes, png);
        assert_eq!(decoded.preview_bgra.len(), 4 * 3 * 4);
        // BGRA order for source pixel (0, 0, 128, 255): B=128, G=0, R=0.
        assert_eq!(&decoded.preview_bgra[..4], &[128, 0, 0, 255]);
    }

    #[test]
    fn decodes_dib_clipboard_and_normalizes_to_png() {
        let dib = sample_dib(4, 4);
        let decoded = decode_clipboard_image(&ClipboardImageData::Dib(dib)).unwrap();
        assert_eq!(decoded.mime_type, "image/png");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        assert_eq!(&decoded.bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn rejects_empty_and_corrupt_payloads() {
        assert!(decode_clipboard_image(&ClipboardImageData::Png(Vec::new())).is_err());
        assert!(decode_clipboard_image(&ClipboardImageData::Dib(vec![0; 20])).is_err());
        assert!(
            decode_clipboard_image(&ClipboardImageData::Encoded(b"not an image".to_vec())).is_err()
        );
    }

    #[test]
    fn non_image_files_fall_back_to_text_paths() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("note.txt");
        std::fs::write(&txt, "hello").unwrap();
        let prepared = prepare_clipboard_payload(ClipboardPayload::Files(vec![txt.clone()]), 4);
        assert!(prepared.images.is_empty());
        assert_eq!(
            prepared.text.as_deref(),
            Some(txt.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn image_files_become_attachments_with_priority_over_text() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        std::fs::write(&png, sample_png(2, 2)).unwrap();
        let txt = dir.path().join("note.txt");
        std::fs::write(&txt, "hello").unwrap();
        let prepared = prepare_clipboard_payload(ClipboardPayload::Files(vec![txt, png]), 4);
        assert_eq!(prepared.images.len(), 1);
        assert!(prepared.text.is_none());
    }

    #[test]
    fn draft_numbers_are_monotonic_and_never_reused() {
        let mut state = ComposerState::new();
        let decoded =
            || decode_clipboard_image(&ClipboardImageData::Png(sample_png(2, 2))).unwrap();
        assert_eq!(state.insert_decoded("a".into(), decoded()), Some(1));
        assert_eq!(state.insert_decoded("b".into(), decoded()), Some(2));
        assert_eq!(state.insert_decoded("c".into(), decoded()), Some(3));
        assert!(state.remove("b").is_some());
        assert_eq!(state.insert_decoded("d".into(), decoded()), Some(4));
        let ids: HashSet<String> = ["a", "c", "d"].into_iter().map(str::to_string).collect();
        let removed = state.retain_tokens(&ids);
        assert!(removed.is_empty());
        state.restore(
            &[ImageAttachment {
                source: None,
                id: "a".into(),
                number: 1,
                mime_type: "image/png".into(),
                width: 2,
                height: 2,
                bytes: sample_png(2, 2),
                reference: None,
            }],
            4,
        );
        assert_eq!(state.next_number, 4);
        assert_eq!(state.alloc_number(), 4);
    }

    #[test]
    fn large_previews_are_downscaled_for_ui() {
        let decoded =
            decode_clipboard_image(&ClipboardImageData::Png(sample_png(3000, 1500))).unwrap();
        assert_eq!((decoded.width, decoded.height), (3000, 1500));
        assert_eq!(decoded.preview_width, PREVIEW_MAX_SIDE);
        assert_eq!(decoded.preview_height, PREVIEW_MAX_SIDE / 2);
    }

    fn attachment(
        id: &str,
        number: u32,
        bytes: Vec<u8>,
        reference: Option<Range<usize>>,
    ) -> ImageAttachment {
        ImageAttachment {
            source: None,
            id: id.into(),
            number,
            mime_type: "image/png".into(),
            width: 2,
            height: 2,
            bytes,
            reference: reference.map(|range| ImageReference {
                start: range.start,
                end: range.end,
            }),
        }
    }

    #[test]
    fn deleting_middle_image_keeps_third_number_and_never_reuses_slot() {
        let mut state = ComposerState::new();
        let decoded =
            || decode_clipboard_image(&ClipboardImageData::Png(sample_png(2, 2))).unwrap();
        assert_eq!(state.insert_decoded("a".into(), decoded()), Some(1));
        assert_eq!(state.insert_decoded("b".into(), decoded()), Some(2));
        assert_eq!(state.insert_decoded("c".into(), decoded()), Some(3));
        let removed = state.remove("b").expect("remove middle");
        assert_eq!(removed.number, 2);
        let remaining: HashSet<String> = ["a", "c"].into_iter().map(str::to_string).collect();
        assert!(state.retain_tokens(&remaining).is_empty());
        let numbers: Vec<(String, u32)> = state
            .items
            .iter()
            .map(|item| (item.id.clone(), item.number))
            .collect();
        assert_eq!(numbers, [("a".into(), 1), ("c".into(), 3)]);
        // New images continue after 3, so the deleted #图片2 is never reused
        // within the draft.
        assert_eq!(state.alloc_number(), 4);
        assert_eq!(state.insert_decoded("d".into(), decoded()), Some(5));
    }

    #[test]
    fn token_pruning_keeps_only_image_attachments_without_references() {
        let png = sample_png(2, 2);
        let mut state = ComposerState::new();
        state.restore(
            &[
                attachment("only", 2, png.clone(), None),
                attachment("linked", 1, png, Some(0..8)),
            ],
            4,
        );
        assert!(!state.find("only").unwrap().tokenized);
        assert!(state.find("linked").unwrap().tokenized);
        let removed = state.retain_tokens(&HashSet::new());
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, "linked");
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].id, "only");
        assert_eq!(state.items[0].number, 2);
        assert_eq!(state.next_number, 4);
    }

    #[test]
    fn attachment_snapshots_only_reference_existing_tokens() {
        let png = sample_png(2, 2);
        let mut state = ComposerState::new();
        state.restore(
            &[
                attachment("img-1", 1, png.clone(), Some(0..8)),
                attachment("img-3", 3, png, Some(12..20)),
            ],
            4,
        );
        let mut ranges = HashMap::new();
        ranges.insert("img-1".to_string(), 0..8);
        let attachments = state.attachments_with_ranges(&ranges);
        assert_eq!(attachments.len(), 2);
        assert_eq!(
            attachments[0].reference,
            Some(ImageReference { start: 0, end: 8 })
        );
        assert_eq!(attachments[1].reference, None);
    }

    #[test]
    fn clipboard_slot_cap_and_corrupt_images_are_reported() {
        let png = sample_png(2, 2);
        let prepared = prepare_clipboard_payload(
            ClipboardPayload::Images(vec![
                ClipboardImageData::Png(png.clone()),
                ClipboardImageData::Encoded(b"broken".to_vec()),
                ClipboardImageData::Png(png.clone()),
                ClipboardImageData::Png(png),
            ]),
            2,
        );
        assert_eq!(prepared.images.len(), 2);
        assert_eq!(prepared.errors.len(), 1);
        assert_eq!(prepared.skipped, 1);
        // A leading image candidate wins over any text fallback in the
        // clipboard payload.
        let mut state = ComposerState::new();
        assert_eq!(
            state.insert_decoded("a".into(), prepared.images[0].clone()),
            Some(1)
        );
        assert_eq!(state.slots_available(), MAX_IMAGE_ATTACHMENTS - 1);
    }

    #[test]
    fn decodes_jpeg_gif_and_bmp_clipboard_candidates() {
        let rgba = RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]));
        for (format, candidate) in [
            (ImageFormat::Jpeg, "jpeg"),
            (ImageFormat::Gif, "gif"),
            (ImageFormat::Bmp, "bmp"),
        ] {
            let mut encoded = Vec::new();
            let image = if format == ImageFormat::Jpeg {
                DynamicImage::ImageRgb8(image::RgbImage::from_pixel(3, 2, image::Rgb([10, 20, 30])))
            } else {
                DynamicImage::ImageRgba8(rgba.clone())
            };
            image
                .write_to(&mut std::io::Cursor::new(&mut encoded), format)
                .unwrap_or_else(|error| panic!("encode {candidate}: {error}"));
            let decoded = decode_clipboard_image(&ClipboardImageData::Encoded(encoded))
                .unwrap_or_else(|error| panic!("decode {candidate}: {error}"));
            assert_eq!((decoded.width, decoded.height), (3, 2), "{candidate}");
            assert_eq!(decoded.preview_bgra.len(), 3 * 2 * 4, "{candidate}");
        }
    }

    #[test]
    fn pending_pastes_apply_fifo_only_when_front_is_ready_and_settle_on_reset() {
        let mut state = ComposerState::new();
        state.queue_pending_paste("p1".into());
        state.queue_pending_paste("p2".into());
        assert_eq!(state.pending_loads(), 2);

        // Second paste finishing first must wait for the first paste so
        // numbering and placement follow paste order.
        assert!(state.complete_pending_paste(
            "p2",
            PreparedClipboard {
                text: Some("second".into()),
                ..PreparedClipboard::default()
            }
        ));
        assert!(state.take_next_ready_paste().is_none());

        assert!(state.complete_pending_paste(
            "p1",
            PreparedClipboard {
                text: Some("first".into()),
                ..PreparedClipboard::default()
            }
        ));
        let (id, first) = state.take_next_ready_paste().expect("first ready");
        assert_eq!(id, "p1");
        assert_eq!(first.text.as_deref(), Some("first"));
        let (id, second) = state.take_next_ready_paste().expect("second ready");
        assert_eq!(id, "p2");
        assert_eq!(second.text.as_deref(), Some("second"));
        assert_eq!(state.pending_loads(), 0);

        // Canceled anchors are pruned; late completions are ignored; reset
        // settles every in-flight operation.
        state.queue_pending_paste("p3".into());
        state.queue_pending_paste("p4".into());
        state.retain_pending_anchors(&HashSet::from(["p4".to_string()]));
        assert_eq!(state.pending_loads(), 1);
        assert!(!state.complete_pending_paste("p3", PreparedClipboard::default()));
        assert!(!state.drop_pending_paste("p3"));
        state.queue_pending_paste("p5".into());
        state.reset();
        assert_eq!(state.pending_loads(), 0);
        assert!(!state.complete_pending_paste("p4", PreparedClipboard::default()));
    }

    #[test]
    fn oversized_and_changed_clipboard_payloads_report_clear_feedback() {
        let too_large = prepare_clipboard_payload(ClipboardPayload::TooLarge, 4);
        assert!(too_large.is_empty());
        assert_eq!(too_large.errors.len(), 1);
        assert!(too_large.errors[0].contains("过大"));
        assert_eq!(too_large.skipped, 0);

        let changed = prepare_clipboard_payload(ClipboardPayload::Changed, 4);
        assert!(changed.is_empty());
        assert!(changed.clipboard_changed);
        assert!(changed.errors.is_empty());
    }
}
