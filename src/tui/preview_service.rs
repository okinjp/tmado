use crate::core::config::{ImageScaleMode, PreviewSettings};
use crate::tui::events::{BackendEvent, TuiEvent};
use image::DynamicImage;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::{halfblocks::Halfblocks, Protocol};
use std::collections::VecDeque;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use tokio::sync::{mpsc, Notify};

/// Identifies one encoded preview result. Includes every input that changes the
/// encoded protocol output, so a matching key can be reused from cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PreviewRenderKey {
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub zoom_bits: u32,
    pub pan_x: i32,
    pub pan_y: i32,
    pub scale_mode: u8,
}

/// Decoded preview image with lazily-created power-of-two downscale levels.
/// Keeping a small pyramid lets zoom/pan encode from a resolution close to the
/// display target instead of repeatedly resizing a large base image.
pub struct PreviewImage {
    base: Arc<DynamicImage>,
    levels: Mutex<Vec<(u32, Arc<DynamicImage>)>>,
    bytes: AtomicU64,
}

fn image_buffer_bytes(image: &DynamicImage) -> u64 {
    (image.width() as u64)
        .saturating_mul(image.height() as u64)
        .saturating_mul(4)
}

impl PreviewImage {
    pub fn new(image: DynamicImage) -> Arc<Self> {
        let bytes = image_buffer_bytes(&image);
        Arc::new(Self {
            base: Arc::new(image),
            levels: Mutex::new(Vec::new()),
            bytes: AtomicU64::new(bytes),
        })
    }

    pub fn base(&self) -> &DynamicImage {
        self.base.as_ref()
    }

    /// Approximate memory held by the base image and all cached downscale levels.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn has_levels(&self) -> bool {
        !self.levels.lock().unwrap().is_empty()
    }

    fn clear_levels(&self) {
        let mut levels = self.levels.lock().unwrap();
        if levels.is_empty() {
            return;
        }
        levels.clear();
        self.bytes
            .store(image_buffer_bytes(&self.base), Ordering::Relaxed);
    }

    fn level(&self, factor: u32) -> Arc<DynamicImage> {
        if factor <= 1 {
            return self.base.clone();
        }
        if let Some((_, image)) = self
            .levels
            .lock()
            .unwrap()
            .iter()
            .find(|(cached_factor, _)| *cached_factor == factor)
        {
            return image.clone();
        }
        let base_w = self.base.width();
        let base_h = self.base.height();
        let scale = 1.0 / factor as f64;
        let target_w = ((base_w as f64 * scale).round().max(1.0)) as u32;
        let target_h = ((base_h as f64 * scale).round().max(1.0)) as u32;
        if target_w >= base_w || target_h >= base_h {
            return self.base.clone();
        }
        let level = if target_w.saturating_mul(2) < base_w || target_h.saturating_mul(2) < base_h {
            // Very large reductions are dominated by per-source-pixel filtering in
            // debug builds; pre-decimate cheaply, then box-average a small buffer.
            let pre_w = target_w.saturating_mul(2).min(base_w);
            let pre_h = target_h.saturating_mul(2).min(base_h);
            let pre = self
                .base
                .resize_exact(pre_w, pre_h, image::imageops::FilterType::Nearest);
            Arc::new(pre.thumbnail_exact(target_w, target_h))
        } else {
            Arc::new(self.base.thumbnail_exact(target_w, target_h))
        };
        let mut levels = self.levels.lock().unwrap();
        if let Some((_, cached)) = levels
            .iter()
            .find(|(cached_factor, _)| *cached_factor == factor)
        {
            return cached.clone();
        }
        let level_bytes = image_buffer_bytes(&level);
        levels.push((factor, level.clone()));
        self.bytes.fetch_add(level_bytes, Ordering::Relaxed);
        level
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ImageCacheKey {
    pub scope: String,
    pub path: PathBuf,
    pub size: u64,
    pub modified_ns: i64,
}

impl ImageCacheKey {
    #[allow(dead_code)]
    pub fn new(path: PathBuf, size: u64, modified: Option<chrono::DateTime<chrono::Utc>>) -> Self {
        Self::new_scoped(String::new(), path, size, modified)
    }

    pub fn new_scoped(
        scope: String,
        path: PathBuf,
        size: u64,
        modified: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Self {
        let modified_ns = modified
            .and_then(|m| m.timestamp_nanos_opt())
            .unwrap_or_else(|| {
                modified
                    .map(|m| m.timestamp_millis().saturating_mul(1_000_000))
                    .unwrap_or(0)
            });
        Self {
            scope,
            path,
            size,
            modified_ns,
        }
    }
}

#[derive(Debug, Default)]
pub struct PreviewStats {
    pub decoded: AtomicU64,
    pub prefetched: AtomicU64,
    pub cache_hits: AtomicU64,
    pub encoded: AtomicU64,
    pub encode_superseded: AtomicU64,
    pub highlighted: AtomicU64,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PreviewStatsSnapshot {
    pub decoded: u64,
    pub prefetched: u64,
    pub cache_hits: u64,
    pub encoded: u64,
    pub encode_superseded: u64,
    pub highlighted: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeKind {
    Active,
    Prefetch,
}

pub struct DecodeRequest {
    pub request_id: u64,
    pub kind: DecodeKind,
    pub path: PathBuf,
    pub cache_key: ImageCacheKey,
    pub bytes: Vec<u8>,
    pub max_pixels: u64,
    pub max_dimension: u32,
    pub cache_bytes: u64,
}

pub struct EncodeRequest {
    pub key: PreviewRenderKey,
    pub image: Arc<PreviewImage>,
    pub area: Rect,
    pub scale_mode: ImageScaleMode,
    pub zoom: f32,
    pub pan: (i32, i32),
}

pub struct HighlightRequest {
    pub request_id: u64,
    pub path: PathBuf,
    pub content: String,
    pub syntax: Option<String>,
}

struct CacheEntry {
    key: ImageCacheKey,
    image: Arc<PreviewImage>,
}

struct ImageCache {
    entries: VecDeque<CacheEntry>,
    limit: u64,
}

impl ImageCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            limit: 0,
        }
    }

    fn lookup(&mut self, key: &ImageCacheKey) -> Option<Arc<PreviewImage>> {
        let pos = self.entries.iter().position(|e| &e.key == key)?;
        let entry = self.entries.remove(pos)?;
        let image = entry.image.clone();
        self.entries.push_back(entry);
        Some(image)
    }

    fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.image.bytes()).sum()
    }

    fn insert(&mut self, key: ImageCacheKey, image: Arc<PreviewImage>, limit: u64) {
        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            self.entries.remove(pos);
        }
        self.limit = limit;
        if limit == 0 || image.bytes() > limit {
            return;
        }
        self.entries.push_back(CacheEntry { key, image });
        self.prune();
    }

    /// Enforce the configured byte limit. Drop cached downscale levels from
    /// existing images before evicting whole entries.
    fn prune(&mut self) {
        if self.limit == 0 {
            self.entries.clear();
            return;
        }
        while self.total_bytes() > self.limit {
            if let Some(entry) = self.entries.iter().find(|entry| entry.image.has_levels()) {
                entry.image.clear_levels();
                continue;
            }
            if self.entries.pop_front().is_none() {
                break;
            }
        }
    }

    fn invalidate_path(&mut self, path: &Path) {
        self.entries.retain(|e| e.key.path != path);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

struct DecodeState {
    active: Option<DecodeRequest>,
    prefetch: VecDeque<DecodeRequest>,
}

struct EncodeState {
    pending: Option<EncodeRequest>,
}

struct HighlightState {
    pending: Option<HighlightRequest>,
}

struct Inner {
    tx: mpsc::Sender<TuiEvent>,
    decode_state: Mutex<DecodeState>,
    decode_notify: Notify,
    encode_state: Mutex<EncodeState>,
    encode_notify: Notify,
    highlight_state: Mutex<HighlightState>,
    highlight_notify: Notify,
    cache: Mutex<ImageCache>,
    picker: RwLock<Arc<Picker>>,
    encode_delay_ms: AtomicU64,
    latest_active_id: AtomicU64,
    stats: PreviewStats,
}

#[derive(Clone)]
pub struct PreviewService {
    inner: Arc<Inner>,
}

impl PreviewService {
    pub fn new(tx: mpsc::Sender<TuiEvent>) -> Self {
        let inner = Arc::new(Inner {
            tx,
            decode_state: Mutex::new(DecodeState {
                active: None,
                prefetch: VecDeque::new(),
            }),
            decode_notify: Notify::new(),
            encode_state: Mutex::new(EncodeState { pending: None }),
            encode_notify: Notify::new(),
            highlight_state: Mutex::new(HighlightState { pending: None }),
            highlight_notify: Notify::new(),
            cache: Mutex::new(ImageCache::new()),
            picker: RwLock::new(Arc::new(Picker::halfblocks())),
            encode_delay_ms: AtomicU64::new(20),
            latest_active_id: AtomicU64::new(0),
            stats: PreviewStats::default(),
        });
        let service = Self { inner };
        tokio::spawn(run_decode_worker(service.inner.clone()));
        tokio::spawn(run_encode_worker(service.inner.clone()));
        tokio::spawn(run_highlight_worker(service.inner.clone()));
        service
    }

    /// Configure the resolved terminal picker once at startup. The protocol and
    /// font metrics do not change while the application is running.
    pub fn set_picker(&self, picker: Picker) {
        *self.inner.picker.write().unwrap() = Arc::new(picker);
    }

    pub fn set_encode_delay_ms(&self, delay_ms: u64) {
        self.inner
            .encode_delay_ms
            .store(delay_ms, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn stats(&self) -> PreviewStatsSnapshot {
        let s = &self.inner.stats;
        PreviewStatsSnapshot {
            decoded: s.decoded.load(Ordering::Relaxed),
            prefetched: s.prefetched.load(Ordering::Relaxed),
            cache_hits: s.cache_hits.load(Ordering::Relaxed),
            encoded: s.encoded.load(Ordering::Relaxed),
            encode_superseded: s.encode_superseded.load(Ordering::Relaxed),
            highlighted: s.highlighted.load(Ordering::Relaxed),
        }
    }

    /// Start a new selection: stale active/prefetch work is dropped and later
    /// results from older request ids are discarded.
    pub fn begin_selection(&self, request_id: u64) {
        self.inner
            .latest_active_id
            .store(request_id, Ordering::SeqCst);
        let mut decode = self.inner.decode_state.lock().unwrap();
        decode.active = None;
        decode.prefetch.clear();
    }

    pub fn cached(&self, key: &ImageCacheKey) -> Option<Arc<PreviewImage>> {
        let mut cache = self.inner.cache.lock().unwrap();
        let hit = cache.lookup(key);
        if hit.is_some() {
            self.inner.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
        }
        hit
    }

    pub fn invalidate_path(&self, path: &Path) {
        self.inner.cache.lock().unwrap().invalidate_path(path);
    }

    pub fn clear_cache(&self) {
        self.inner.cache.lock().unwrap().entries.clear();
    }

    #[cfg(test)]
    pub fn cache_entries(&self) -> usize {
        self.inner.cache.lock().unwrap().len()
    }

    #[cfg(test)]
    pub fn cache_bytes(&self) -> u64 {
        self.inner.cache.lock().unwrap().total_bytes()
    }

    pub async fn request_decode(&self, req: DecodeRequest) {
        let active_id = self.inner.latest_active_id.load(Ordering::SeqCst);
        if req.request_id < active_id {
            return;
        }
        if let Some(image) = self.cached(&req.cache_key) {
            if req.kind == DecodeKind::Active {
                let _ = self
                    .inner
                    .tx
                    .send(TuiEvent::Backend(BackendEvent::PreviewDecoded {
                        request_id: req.request_id,
                        path: req.path.clone(),
                        result: Ok(image),
                    }))
                    .await;
            }
            return;
        }

        match req.kind {
            DecodeKind::Active => {
                self.inner
                    .latest_active_id
                    .fetch_max(req.request_id, Ordering::SeqCst);
                let mut state = self.inner.decode_state.lock().unwrap();
                state.active = Some(req);
                drop(state);
                self.inner.decode_notify.notify_one();
            }
            DecodeKind::Prefetch => self.request_prefetch(req),
        }
    }

    pub fn request_prefetch(&self, req: DecodeRequest) {
        if req.kind != DecodeKind::Prefetch {
            return;
        }
        let active_id = self.inner.latest_active_id.load(Ordering::SeqCst);
        if req.request_id != active_id {
            return;
        }
        let mut state = self.inner.decode_state.lock().unwrap();
        if state.prefetch.len() >= 8 {
            return;
        }
        state.prefetch.push_back(req);
        drop(state);
        self.inner.decode_notify.notify_one();
    }

    pub fn request_encode(&self, req: EncodeRequest) {
        let mut state = self.inner.encode_state.lock().unwrap();
        if state.pending.as_ref().map(|p| p.key) == Some(req.key) {
            return;
        }
        state.pending = Some(req);
        drop(state);
        self.inner.encode_notify.notify_one();
    }

    pub fn request_highlight(&self, req: HighlightRequest) {
        if req.content.len() > MAX_SYNTAX_HIGHLIGHT_BYTES {
            return;
        }
        let mut state = self.inner.highlight_state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .map(|p| p.request_id == req.request_id && p.path == req.path)
            == Some(true)
        {
            return;
        }
        state.pending = Some(req);
        drop(state);
        self.inner.highlight_notify.notify_one();
    }
}

pub const MAX_SYNTAX_HIGHLIGHT_BYTES: usize = 262_144;

async fn run_decode_worker(inner: Arc<Inner>) {
    loop {
        let req = loop {
            let notified = inner.decode_notify.notified();
            let next = {
                let mut state = inner.decode_state.lock().unwrap();
                state.active.take().or_else(|| state.prefetch.pop_front())
            };
            if let Some(req) = next {
                break req;
            }
            notified.await;
        };

        let request_id = req.request_id;
        let kind = req.kind;
        let max_pixels = req.max_pixels;
        let max_dimension = req.max_dimension;
        let format = crate::core::image_format::image_format_for_path(&req.path);
        let bytes = req.bytes;
        let result = match tokio::task::spawn_blocking(move || {
            decode_image_bytes_with_format(&bytes, max_pixels, max_dimension, format)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(format!("Decode worker failed: {}", error)),
        };

        let current = inner.latest_active_id.load(Ordering::SeqCst) == request_id;
        if !current {
            continue;
        }

        match result {
            Ok(image) => {
                let image = PreviewImage::new(image);
                inner.cache.lock().unwrap().insert(
                    req.cache_key.clone(),
                    image.clone(),
                    req.cache_bytes,
                );
                match kind {
                    DecodeKind::Active => {
                        inner.stats.decoded.fetch_add(1, Ordering::Relaxed);
                        let _ = inner
                            .tx
                            .send(TuiEvent::Backend(BackendEvent::PreviewDecoded {
                                request_id,
                                path: req.path,
                                result: Ok(image),
                            }))
                            .await;
                    }
                    DecodeKind::Prefetch => {
                        inner.stats.prefetched.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Err(error) => {
                if kind == DecodeKind::Active {
                    let _ = inner
                        .tx
                        .send(TuiEvent::Backend(BackendEvent::PreviewDecoded {
                            request_id,
                            path: req.path,
                            result: Err(error),
                        }))
                        .await;
                }
            }
        }
    }
}

async fn run_encode_worker(inner: Arc<Inner>) {
    loop {
        let req = loop {
            let notified = inner.encode_notify.notified();
            let has_pending = inner.encode_state.lock().unwrap().pending.is_some();
            if !has_pending {
                notified.await;
                continue;
            }
            let delay_ms = inner.encode_delay_ms.load(Ordering::Relaxed);
            if delay_ms == 0 {
                if let Some(req) = inner.encode_state.lock().unwrap().pending.take() {
                    break req;
                }
                continue;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(delay_ms);
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    if let Some(req) = inner.encode_state.lock().unwrap().pending.take() {
                        break req;
                    }
                }
                _ = notified => {
                    // A newer request arrived: restart the coalescing window.
                }
            }
        };
        let key = req.key;
        let picker = inner.picker.read().unwrap().clone();
        let result = match tokio::task::spawn_blocking(move || encode_image(req, &picker)).await {
            Ok(result) => result,
            Err(error) => Err(format!("Encode worker failed: {}", error)),
        };
        inner.cache.lock().unwrap().prune();
        let superseded = {
            let state = inner.encode_state.lock().unwrap();
            state
                .pending
                .as_ref()
                .map(|pending| pending.key != key)
                .unwrap_or(false)
        };
        if superseded {
            inner
                .stats
                .encode_superseded
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        inner.stats.encoded.fetch_add(1, Ordering::Relaxed);
        let result = result.map(Arc::new);
        let _ = inner
            .tx
            .send(TuiEvent::Backend(BackendEvent::PreviewEncoded {
                key,
                result,
            }))
            .await;
    }
}

async fn run_highlight_worker(inner: Arc<Inner>) {
    loop {
        let req = loop {
            let notified = inner.highlight_notify.notified();
            let next = inner.highlight_state.lock().unwrap().pending.take();
            if let Some(req) = next {
                break req;
            }
            notified.await;
        };
        let request_id = req.request_id;
        let path = req.path;
        let content = req.content;
        let syntax = req.syntax;
        let path_for_worker = path.clone();
        let lines = match tokio::task::spawn_blocking(move || {
            highlight_with_default_sets_syntax(&path_for_worker, &content, syntax.as_deref())
        })
        .await
        {
            Ok(lines) => lines,
            Err(error) => {
                log::debug!("Syntax highlight worker failed: {}", error);
                Vec::new()
            }
        };
        let superseded = inner
            .highlight_state
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .map(|p| p.request_id != request_id)
            .unwrap_or(false);
        if superseded {
            continue;
        }
        inner.stats.highlighted.fetch_add(1, Ordering::Relaxed);
        let _ = inner
            .tx
            .send(TuiEvent::Backend(BackendEvent::PreviewHighlighted {
                request_id,
                path,
                lines,
            }))
            .await;
    }
}

pub fn decode_image_bytes(
    bytes: &[u8],
    max_pixels: u64,
    max_dimension: u32,
) -> Result<DynamicImage, String> {
    decode_image_bytes_with_format(bytes, max_pixels, max_dimension, None)
}

fn image_reader_for_bytes(
    bytes: &[u8],
    format: Option<image::ImageFormat>,
) -> Result<image::ImageReader<Cursor<&[u8]>>, String> {
    let reader = match format {
        Some(format) => image::ImageReader::with_format(Cursor::new(bytes), format),
        None => image::ImageReader::new(Cursor::new(bytes)),
    };
    // Prefer magic-byte detection when available, while retaining the
    // extension hint for formats without a reliable signature (for example TGA).
    reader
        .with_guessed_format()
        .map_err(|e| format!("Failed to load image: {}", e))
}

pub fn decode_image_bytes_with_format(
    bytes: &[u8],
    max_pixels: u64,
    max_dimension: u32,
    format: Option<image::ImageFormat>,
) -> Result<DynamicImage, String> {
    let reader = image_reader_for_bytes(bytes, format)?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| format!("Failed to load image: {}", e))?;
    let pixels = width as u64 * height as u64;
    if max_pixels > 0 && pixels > max_pixels {
        return Err(format!(
            "Image too large ({}x{} = {:.1}MP > {:.1}MP); raise [preview] max_pixels to allow",
            width,
            height,
            pixels as f64 / 1_048_576.0,
            max_pixels as f64 / 1_048_576.0
        ));
    }
    let mut image = image_reader_for_bytes(bytes, format)?
        .decode()
        .map_err(|e| format!("Failed to load image: {}", e))?;
    if max_dimension > 0 && (image.width() > max_dimension || image.height() > max_dimension) {
        // thumbnail() uses a fast integer downscale and is cheaper than a full
        // Triangle resize for very large images while keeping preview quality.
        image = image.thumbnail(max_dimension, max_dimension);
    }
    Ok(image)
}

pub fn encode_image(
    req: EncodeRequest,
    picker: &Picker,
) -> Result<ratatui_image::protocol::Protocol, String> {
    let orig = req.image.base();
    let (iw, ih) = (orig.width() as f32, orig.height() as f32);
    let font = picker.font_size();
    let fw = font.width.max(1) as f32;
    let fh = font.height.max(1) as f32;
    let inner_w = req.area.width as f32;
    let inner_h = req.area.height as f32;
    if inner_w <= 0.0 || inner_h <= 0.0 {
        return Err("Empty preview area".to_string());
    }

    let native_w = (iw / fw).max(1.0);
    let native_h = (ih / fh).max(1.0);
    let (base_w, base_h) = match req.scale_mode {
        ImageScaleMode::FitAll => {
            let scale = (inner_w / native_w).min(inner_h / native_h);
            (native_w * scale, native_h * scale)
        }
        ImageScaleMode::FitWidth => {
            let scale = inner_w / native_w;
            (inner_w, native_h * scale)
        }
        ImageScaleMode::FitHeight => {
            let scale = inner_h / native_h;
            (native_w * scale, inner_h)
        }
        ImageScaleMode::ActualSize => (native_w, native_h),
    };

    let zoom = req.zoom.max(1.0);
    let display_w = (base_w * zoom).max(1.0);
    let display_h = (base_h * zoom).max(1.0);
    let visible_w = inner_w.min(display_w);
    let visible_h = inner_h.min(display_h);

    let free_x = (display_w - inner_w).max(0.0);
    let free_y = (display_h - inner_h).max(0.0);
    let left = (free_x / 2.0 + req.pan.0 as f32).clamp(0.0, free_x);
    let top = (free_y / 2.0 + req.pan.1 as f32).clamp(0.0, free_y);

    let source_per_cell_x = iw / display_w;
    let source_per_cell_y = ih / display_h;
    let max_x = orig.width().saturating_sub(1);
    let max_y = orig.height().saturating_sub(1);
    let crop_x = (left * source_per_cell_x).round().clamp(0.0, max_x as f32) as u32;
    let crop_y = (top * source_per_cell_y).round().clamp(0.0, max_y as f32) as u32;
    let crop_w = ((visible_w * source_per_cell_x).round() as u32)
        .max(1)
        .min(orig.width().saturating_sub(crop_x))
        .min(iw as u32);
    let crop_h = ((visible_h * source_per_cell_y).round() as u32)
        .max(1)
        .min(orig.height().saturating_sub(crop_y))
        .min(ih as u32);

    if crop_w == 0 || crop_h == 0 {
        return Err("Invalid crop region".to_string());
    }

    if picker.protocol_type() == ratatui_image::picker::ProtocolType::Halfblocks {
        let font = picker.font_size();
        let font = (font.width.max(1), font.height.max(1));
        let proto_area = protocol_cell_area(crop_w, crop_h, req.area, font);
        // Keep ~2x supersampling relative to the final halfblock pixel grid.
        let target_w = (proto_area.width as f32 * 2.0).max(1.0);
        let target_h = (proto_area.height as f32 * 4.0).max(1.0);
        let factor = choose_level_factor(crop_w, crop_h, target_w, target_h, req.scale_mode);
        let level = req.image.level(factor);
        let cropped = crop_from_level(
            &level,
            orig.width(),
            orig.height(),
            crop_x,
            crop_y,
            crop_w,
            crop_h,
        );
        let halfblocks = Halfblocks::new(cropped, proto_area.into()).map_err(|e| e.to_string())?;
        return Ok(Protocol::Halfblocks(halfblocks));
    }

    let max_px_w = req.area.width as f32 * fw;
    let max_px_h = req.area.height as f32 * fh;
    let ratio = (max_px_w / crop_w as f32).min(max_px_h / crop_h as f32);
    let target_w = (crop_w as f32 * ratio).ceil().max(1.0);
    let target_h = (crop_h as f32 * ratio).ceil().max(1.0);
    let factor = choose_level_factor(crop_w, crop_h, target_w, target_h, req.scale_mode);
    let level = req.image.level(factor);
    let cropped = crop_from_level(
        &level,
        orig.width(),
        orig.height(),
        crop_x,
        crop_y,
        crop_w,
        crop_h,
    );
    let resize = match req.scale_mode {
        // Fit modes must fill the available frame, including tiny images;
        // ActualSize keeps native pixel scale.
        ImageScaleMode::ActualSize => ratatui_image::Resize::Fit(None),
        _ => ratatui_image::Resize::Scale(None),
    };
    picker
        .new_protocol(cropped, req.area.into(), resize)
        .map_err(|e| e.to_string())
}

fn choose_level_factor(
    crop_w: u32,
    crop_h: u32,
    target_w: f32,
    target_h: f32,
    scale_mode: ImageScaleMode,
) -> u32 {
    if matches!(scale_mode, ImageScaleMode::ActualSize) {
        return 1;
    }
    let bound = (crop_w as f32 / target_w.max(1.0))
        .min(crop_h as f32 / target_h.max(1.0))
        .floor();
    if bound < 2.0 {
        return 1;
    }
    let mut factor = 1u32;
    while (factor.saturating_mul(2)) as f32 <= bound {
        factor *= 2;
    }
    factor
}

fn crop_from_level(
    level: &DynamicImage,
    base_w: u32,
    base_h: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
) -> DynamicImage {
    if level.width() == base_w && level.height() == base_h {
        return level.crop_imm(crop_x, crop_y, crop_w, crop_h);
    }
    let sx = level.width() as f64 / base_w as f64;
    let sy = level.height() as f64 / base_h as f64;
    let lx = ((crop_x as f64 * sx).round() as u32).min(level.width().saturating_sub(1));
    let ly = ((crop_y as f64 * sy).round() as u32).min(level.height().saturating_sub(1));
    let lw = ((crop_w as f64 * sx).round() as u32)
        .max(1)
        .min(level.width().saturating_sub(lx));
    let lh = ((crop_h as f64 * sy).round() as u32)
        .max(1)
        .min(level.height().saturating_sub(ly));
    level.crop_imm(lx, ly, lw, lh)
}

fn fit_area_proportionally(width: u32, height: u32, nwidth: u32, nheight: u32) -> (u32, u32) {
    let wratio = nwidth as f64 / width as f64;
    let hratio = nheight as f64 / height as f64;
    let ratio = wratio.min(hratio);
    let nw = ((width as f64 * ratio).round() as u64).max(1);
    let nh = ((height as f64 * ratio).round() as u64).max(1);
    (nw as u32, nh as u32)
}

fn protocol_cell_area(crop_w: u32, crop_h: u32, area: Rect, font: (u16, u16)) -> Rect {
    let max_w = area.width as u32 * font.0 as u32;
    let max_h = area.height as u32 * font.1 as u32;
    let (pw, ph) = fit_area_proportionally(crop_w, crop_h, max_w, max_h);
    let width = (pw as f32 / font.0 as f32).ceil() as u16;
    let height = (ph as f32 / font.1 as f32).ceil() as u16;
    Rect::new(0, 0, width.max(1), height.max(1))
}

pub(crate) fn highlight_content(
    syntax_set: &SyntaxSet,
    theme_set: &ThemeSet,
    path: &Path,
    content: &str,
) -> Vec<ratatui::text::Line<'static>> {
    highlight_content_with_syntax(syntax_set, theme_set, path, content, None)
}

pub(crate) fn highlight_content_with_syntax(
    syntax_set: &SyntaxSet,
    theme_set: &ThemeSet,
    path: &Path,
    content: &str,
    syntax_name: Option<&str>,
) -> Vec<ratatui::text::Line<'static>> {
    if syntax_name
        .map(|name| name.eq_ignore_ascii_case("none"))
        .unwrap_or(false)
    {
        return LinesWithEndings::from(content)
            .map(|line| ratatui::text::Line::from(line.trim_end_matches(['\r', '\n']).to_string()))
            .collect();
    }
    let syntax = match syntax_name {
        Some(name) => syntax_set
            .find_syntax_by_token(name)
            .or_else(|| syntax_set.find_syntax_by_name(name))
            .unwrap_or_else(|| syntax_set.find_syntax_plain_text()),
        None => syntax_set
            .find_syntax_for_file(path)
            .ok()
            .flatten()
            .unwrap_or_else(|| syntax_set.find_syntax_plain_text()),
    };
    let theme: &Theme = theme_set
        .themes
        .get("base16-ocean.dark")
        .or_else(|| theme_set.themes.values().next())
        .expect("syntect default theme set is not empty");
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut lines = Vec::new();
    for line in LinesWithEndings::from(content) {
        let ranges = highlighter
            .highlight_line(line, syntax_set)
            .unwrap_or_default();
        let mut spans = Vec::new();
        for (style, text) in ranges {
            let text = text.trim_end_matches(['\r', '\n']);
            if text.is_empty() {
                continue;
            }
            let mut ratatui_style = Style::default().fg(Color::Rgb(
                style.foreground.r,
                style.foreground.g,
                style.foreground.b,
            ));
            if style.font_style.contains(FontStyle::BOLD) {
                ratatui_style = ratatui_style.add_modifier(Modifier::BOLD);
            }
            if style.font_style.contains(FontStyle::ITALIC) {
                ratatui_style = ratatui_style.add_modifier(Modifier::ITALIC);
            }
            if style.font_style.contains(FontStyle::UNDERLINE) {
                ratatui_style = ratatui_style.add_modifier(Modifier::UNDERLINED);
            }
            spans.push(ratatui::text::Span::styled(text.to_string(), ratatui_style));
        }
        lines.push(ratatui::text::Line::from(spans));
    }
    lines
}

fn default_syntax_sets() -> &'static (SyntaxSet, ThemeSet) {
    static SETS: OnceLock<(SyntaxSet, ThemeSet)> = OnceLock::new();
    SETS.get_or_init(|| {
        (
            SyntaxSet::load_defaults_newlines(),
            ThemeSet::load_defaults(),
        )
    })
}

pub fn highlight_with_default_sets(
    path: &Path,
    content: &str,
) -> Vec<ratatui::text::Line<'static>> {
    highlight_with_default_sets_syntax(path, content, None)
}

pub fn highlight_with_default_sets_syntax(
    path: &Path,
    content: &str,
    syntax: Option<&str>,
) -> Vec<ratatui::text::Line<'static>> {
    let (syntax_set, theme_set) = default_syntax_sets();
    highlight_content_with_syntax(syntax_set, theme_set, path, content, syntax)
}

/// Convenience helper to build a decode request with the effective settings.
pub fn build_decode_request(
    request_id: u64,
    kind: DecodeKind,
    path: PathBuf,
    cache_key: ImageCacheKey,
    bytes: Vec<u8>,
    settings: &PreviewSettings,
) -> DecodeRequest {
    DecodeRequest {
        request_id,
        kind,
        path,
        cache_key,
        bytes,
        max_pixels: settings.max_pixels,
        max_dimension: settings.max_dimension,
        cache_bytes: settings.cache_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_image_cache_lru_and_byte_limit() {
        let mut cache = ImageCache::new();
        let img = PreviewImage::new(DynamicImage::new_rgba8(10, 10)); // 400 bytes
        let key1 = ImageCacheKey::new(PathBuf::from("a.png"), 1, None);
        let key2 = ImageCacheKey::new(PathBuf::from("b.png"), 1, None);
        let key3 = ImageCacheKey::new(PathBuf::from("c.png"), 1, None);
        cache.insert(key1.clone(), img.clone(), 1000);
        cache.insert(key2.clone(), img.clone(), 1000);
        assert!(cache.lookup(&key1).is_some());
        cache.insert(key3.clone(), img.clone(), 1000);
        // key2 is least recently used and evicted; total limit is 1000 bytes.
        assert!(cache.lookup(&key2).is_none());
        assert!(cache.lookup(&key1).is_some());
        assert!(cache.lookup(&key3).is_some());
        assert!(cache.total_bytes() <= 1000);
        cache.invalidate_path(Path::new("a.png"));
        assert!(cache.lookup(&key1).is_none());
        cache.insert(key1.clone(), img.clone(), 100);
        assert!(cache.lookup(&key1).is_none());
    }

    #[test]
    fn test_image_cache_accounts_for_downscale_levels() {
        let mut cache = ImageCache::new();
        let img = PreviewImage::new(DynamicImage::new_rgba8(10, 10)); // 400 bytes
        let level = img.level(2);
        assert_eq!((level.width(), level.height()), (5, 5));
        assert_eq!(img.bytes(), 500);

        let key1 = ImageCacheKey::new(PathBuf::from("a.png"), 1, None);
        let key2 = ImageCacheKey::new(PathBuf::from("b.png"), 1, None);
        cache.insert(key1.clone(), img, 600);
        let other = PreviewImage::new(DynamicImage::new_rgba8(10, 10));
        cache.insert(key2.clone(), other, 600);
        // key1 (500 bytes with its level) pushes the cache over the limit;
        // dropping levels first still leaves 800 bytes, so key1 is evicted.
        assert!(cache.lookup(&key1).is_none());
        assert!(cache.lookup(&key2).is_some());
        assert_eq!(cache.total_bytes(), 400);
    }

    #[test]
    fn test_image_cache_prunes_levels_added_after_insert() {
        let mut cache = ImageCache::new();
        let first = PreviewImage::new(DynamicImage::new_rgba8(10, 10));
        let key1 = ImageCacheKey::new(PathBuf::from("a.png"), 1, None);
        let key2 = ImageCacheKey::new(PathBuf::from("b.png"), 1, None);
        let key3 = ImageCacheKey::new(PathBuf::from("c.png"), 1, None);
        cache.insert(key1.clone(), first.clone(), 1000);
        cache.insert(
            key2.clone(),
            PreviewImage::new(DynamicImage::new_rgba8(10, 10)),
            1000,
        );
        assert_eq!(cache.total_bytes(), 800);

        let cached = cache.lookup(&key1).unwrap();
        cached.level(2);
        assert_eq!(cache.total_bytes(), 900);
        cache.insert(
            key3.clone(),
            PreviewImage::new(DynamicImage::new_rgba8(10, 10)),
            1000,
        );
        assert!(cache.lookup(&key2).is_none());
        assert!(cache.lookup(&key1).is_some());
        assert!(cache.lookup(&key3).is_some());
        assert_eq!(cache.total_bytes(), 800);
    }

    #[test]
    fn test_supported_image_formats_decode() {
        use crate::core::image_format::is_image_preview;
        use image::ImageFormat;

        let mut tested = Vec::new();
        for format in ImageFormat::all() {
            if !format.reading_enabled() || !format.writing_enabled() {
                continue;
            }
            let image = if format == ImageFormat::Farbfeld {
                DynamicImage::ImageRgba16(image::ImageBuffer::from_pixel(
                    4,
                    3,
                    image::Rgba([1000u16, 2000, 3000, 65535]),
                ))
            } else if format == ImageFormat::OpenExr {
                DynamicImage::ImageRgba32F(image::ImageBuffer::from_pixel(
                    4,
                    3,
                    image::Rgba([0.2f32, 0.4, 0.6, 1.0]),
                ))
            } else if format == ImageFormat::Hdr {
                DynamicImage::ImageRgb32F(image::ImageBuffer::from_pixel(
                    4,
                    3,
                    image::Rgb([0.2f32, 0.4, 0.6]),
                ))
            } else {
                let mut image = DynamicImage::new_rgba8(4, 3);
                for (x, y, pixel) in image.as_mut_rgba8().unwrap().enumerate_pixels_mut() {
                    *pixel = image::Rgba([(x * 60) as u8, (y * 80) as u8, 120, 255]);
                }
                image
            };
            let mut bytes = Vec::new();
            image
                .write_to(&mut Cursor::new(&mut bytes), format)
                .unwrap_or_else(|error| panic!("failed to encode {format:?}: {error}"));
            let decoded = decode_image_bytes_with_format(&bytes, 100, 32, Some(format))
                .unwrap_or_else(|error| panic!("failed to decode {format:?}: {error}"));
            assert_eq!(
                (decoded.width(), decoded.height()),
                (4, 3),
                "unexpected dimensions for {format:?}"
            );
            let ext = format.extensions_str()[0];
            assert!(
                is_image_preview(std::path::Path::new(&format!("sample.{ext}"))),
                "format {format:?} ({ext}) is not classified as an image"
            );
            tested.push(format);
        }
        for format in [
            ImageFormat::Tiff,
            ImageFormat::WebP,
            ImageFormat::Qoi,
            ImageFormat::OpenExr,
        ] {
            assert!(tested.contains(&format), "missing {format:?}");
        }
    }

    #[test]
    fn test_decode_rejects_pixel_limit_and_downscales_dimension() {
        let mut png = image::RgbaImage::new(64, 48);
        for (x, y, pixel) in png.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x * 4) as u8, (y * 5) as u8, 120, 255]);
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(png)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        let error = decode_image_bytes(&bytes, 100, 0).unwrap_err();
        assert!(error.contains("max_pixels"));
        let img = decode_image_bytes(&bytes, 100_000, 32).unwrap();
        assert_eq!(img.width(), 32);
        assert_eq!(img.height(), 24);
    }

    #[tokio::test]
    async fn test_encode_worker_coalesces_rapid_requests() {
        use crate::core::config::ImageScaleMode;
        let (tx, mut rx) = mpsc::channel(100);
        let service = PreviewService::new(tx);
        service.set_encode_delay_ms(60);
        let area = Rect::new(0, 0, 20, 10);
        let image = PreviewImage::new(DynamicImage::new_rgba8(16, 16));
        let make_key = |generation: u64, zoom: f32| PreviewRenderKey {
            generation,
            width: area.width,
            height: area.height,
            zoom_bits: zoom.to_bits(),
            pan_x: 0,
            pan_y: 0,
            scale_mode: 0,
        };
        let key_a = make_key(1, 1.0);
        let key_b = make_key(1, 1.1);
        service.request_encode(EncodeRequest {
            key: key_a,
            image: image.clone(),
            area,
            scale_mode: ImageScaleMode::FitAll,
            zoom: 1.0,
            pan: (0, 0),
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        service.request_encode(EncodeRequest {
            key: key_b,
            image,
            area,
            scale_mode: ImageScaleMode::FitAll,
            zoom: 1.1,
            pan: (0, 0),
        });
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("encode worker timed out")
            .expect("channel closed");
        match event {
            TuiEvent::Backend(BackendEvent::PreviewEncoded { key, result }) => {
                assert_eq!(key, key_b);
                assert!(result.is_ok());
            }
            _ => panic!("unexpected event"),
        }
        let stats = service.stats();
        assert_eq!(stats.encoded, 1);
        assert_eq!(stats.encode_superseded, 0);
    }

    #[test]
    fn test_highlight_worker_function_styles_rust() {
        let lines = highlight_with_default_sets(Path::new("main.rs"), "fn main() {}\n");
        assert!(!lines.is_empty());
        assert!(lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .any(|s| s.style.fg.is_some()));
    }
}
