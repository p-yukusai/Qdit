//! Asset cache: media metadata, thumbnails, filmstrips and draw-ready stills.
//!
//! Only small, draw-ready data is kept per asset: a 160x90 thumbnail, the six
//! filmstrip frames and the waveform envelope. Decoded full-size stills are not
//! retained, and resized stills live in a byte-budgeted cache, so the memory an
//! asset costs stays close to (and usually well under) the size of the file
//! instead of growing with its pixel dimensions.

use crate::ff::{self, WaveBin};
use crate::media::{self, ImageBuf, MediaAsset, MediaKind};
use crate::model::FitMode;
use crate::render::ScaleFilter;
use anyhow::Result;
use parking_lot::Mutex;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;

pub struct Asset {
    pub media: MediaAsset,
    pub thumb: Option<ImageBuf>,
    /// Evenly spaced stills used as a timeline filmstrip.
    pub filmstrip: Vec<ImageBuf>,
}

/// What one cached asset costs in memory, next to the size of its file.
#[derive(Clone, Debug)]
pub struct AssetFootprint {
    pub name: String,
    /// Bytes of decoded data kept for this asset (thumbnail, filmstrip,
    /// waveform, resized stills).
    pub cached: usize,
    /// Size of the source file on disk.
    pub file: u64,
}

/// Stereo min/max/RMS envelope for waveform drawing (fixed time per bin).
#[derive(Clone)]
pub struct Peaks {
    pub bin_secs: f64,
    pub stereo: bool,
    pub left: Arc<Vec<WaveBin>>,
    pub right: Arc<Vec<WaveBin>>,
}

/// Key of a still resized for drawing: path, size, fit mode and filter.
type ScaledKey = (PathBuf, u32, u32, u8, u8);

/// Stills are decoded one at a time.
///
/// A 4K photo needs tens of megabytes while it is decoded and scaled; decoding
/// a folder of them in parallel (which the asset loader and a multi-track render
/// would both do) multiplies that by the number of images. Serialising costs a
/// few milliseconds per image and keeps the peak at one picture.
static STILL_DECODE: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Bytes of resized stills that may be cached for drawing.
///
/// A frame at the preview size is a few megabytes, so this keeps the handful
/// that are on screen while making sure a project full of photos cannot add up
/// to hundreds of megabytes. At least one entry always survives eviction, so
/// whatever is being drawn right now stays cached.
const SCALED_BUDGET: usize = 24 * 1024 * 1024;

#[derive(Default)]
struct ScaledCache {
    /// Most recently used last.
    entries: Vec<(ScaledKey, Arc<ImageBuf>)>,
    bytes: usize,
}

impl ScaledCache {
    fn get(&mut self, key: &ScaledKey) -> Option<Arc<ImageBuf>> {
        let index = self.entries.iter().position(|(entry, _)| entry == key)?;
        let entry = self.entries.remove(index);
        let frame = entry.1.clone();
        self.entries.push(entry);
        Some(frame)
    }

    fn insert(&mut self, key: ScaledKey, frame: Arc<ImageBuf>) {
        self.entries.retain(|(entry, _)| entry != &key);
        self.bytes += frame.bytes();
        self.entries.push((key, frame));
        while self.bytes > SCALED_BUDGET && self.entries.len() > 1 {
            let (_, evicted) = self.entries.remove(0);
            self.bytes = self.bytes.saturating_sub(evicted.bytes());
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

#[derive(Default)]
pub struct AssetCache {
    map: Mutex<HashMap<PathBuf, Arc<Asset>>>,
    scaled: Mutex<ScaledCache>,
    peaks: Mutex<HashMap<PathBuf, Arc<Peaks>>>,
}

impl AssetCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, path: &Path) -> Option<Arc<Asset>> {
        self.map.lock().get(path).cloned()
    }

    pub fn insert(&self, asset: Asset) -> Arc<Asset> {
        let arc = Arc::new(asset);
        self.map.lock().insert(arc.media.path.clone(), arc.clone());
        self.scaled.lock().clear();
        arc
    }

    pub fn len(&self) -> usize {
        self.map.lock().len()
    }

    pub fn clear_scaled(&self) {
        self.scaled.lock().clear();
    }

    /// Bytes currently held by the resized still cache (for diagnostics).
    #[cfg(test)]
    pub fn scaled_bytes(&self) -> usize {
        self.scaled.lock().bytes
    }

    /// What every cached asset currently costs in memory, largest first.
    ///
    /// This is what the status bar reports when the pointer rests on the cache
    /// counter: the thumbnail, filmstrip, waveform envelope and any resized
    /// stills kept for drawing, next to the size of the file itself.
    pub fn footprints(&self) -> Vec<AssetFootprint> {
        let map = self.map.lock();
        let peaks = self.peaks.lock();
        let scaled = self.scaled.lock();
        let mut out: Vec<AssetFootprint> = map
            .iter()
            .map(|(path, asset)| {
                let mut cached = asset.thumb.as_ref().map(ImageBuf::bytes).unwrap_or(0);
                cached += asset.filmstrip.iter().map(ImageBuf::bytes).sum::<usize>();
                if let Some(peaks) = peaks.get(path) {
                    cached += peaks.left.len() * std::mem::size_of::<WaveBin>();
                    cached += peaks.right.len() * std::mem::size_of::<WaveBin>();
                }
                cached += scaled
                    .entries
                    .iter()
                    .filter(|((entry_path, ..), _)| entry_path == path)
                    .map(|(_, frame)| frame.bytes())
                    .sum::<usize>();
                AssetFootprint {
                    name: asset.media.name.clone(),
                    cached,
                    file: std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0),
                }
            })
            .collect();
        out.sort_by(|a, b| b.cached.cmp(&a.cached).then_with(|| a.name.cmp(&b.name)));
        out
    }

    /// Drop cached media that is no longer referenced by the current project.
    /// Switching projects otherwise leaves decoded stills and waveform
    /// envelopes resident for the lifetime of the process.
    pub fn retain_paths(&self, keep: &HashSet<PathBuf>) {
        self.map.lock().retain(|path, _| keep.contains(path));
        {
            let mut scaled = self.scaled.lock();
            scaled.entries.retain(|((path, ..), _)| keep.contains(path));
            scaled.bytes = scaled.entries.iter().map(|(_, frame)| frame.bytes()).sum();
        }
        self.peaks.lock().retain(|path, _| keep.contains(path));
    }

    /// Drop every cached piece for one media path (used when its last clip is
    /// removed).
    pub fn remove(&self, path: &Path) {
        self.map.lock().remove(path);
        {
            let mut scaled = self.scaled.lock();
            scaled
                .entries
                .retain(|((entry, ..), _)| entry.as_path() != path);
            scaled.bytes = scaled.entries.iter().map(|(_, frame)| frame.bytes()).sum();
        }
        self.peaks.lock().remove(path);
    }

    pub fn peaks(&self, path: &Path) -> Option<Arc<Peaks>> {
        self.peaks.lock().get(path).cloned()
    }

    /// Fast phase: probe metadata (and decoded stills for images) and make the
    /// asset usable immediately, before thumbnails/waveforms are cached.
    pub fn probe_asset(&self, path: &Path) -> Result<Arc<Asset>> {
        if let Some(existing) = self.get(path) {
            return Ok(existing);
        }
        let media = media::probe_cached(path)?;
        Ok(self.insert(Asset {
            media,
            thumb: None,
            filmstrip: Vec::new(),
        }))
    }

    /// Slow phase: build the thumbnail (or image thumbnail) and waveform peaks.
    /// Returns true when new data was added.
    pub fn cache_art(&self, path: &Path, hw_decode: Option<&[String]>) -> bool {
        let Some(asset) = self.get(path) else {
            return false;
        };
        let mut changed = false;
        let media = asset.media.clone();

        if asset.thumb.is_none() {
            let thumb = if media.kind == MediaKind::Image {
                // One decode to build the thumbnail; the picture itself is only
                // decoded again when it is drawn at layout size.
                let guard = STILL_DECODE.lock();
                let thumb = media::load_still(path)
                    .ok()
                    .map(|still| fit_thumb(&still, 160, 90));
                drop(guard);
                thumb
            } else if let Some(cached) = load_cached_thumb(path) {
                Some(cached)
            } else {
                let at = (media.duration.min(0.5)).max(0.0);
                ff::extract_frame(path, at, 160, 90, hw_decode)
                    .ok()
                    .map(|bgra| {
                        let thumb = ImageBuf {
                            width: 160,
                            height: 90,
                            bgra: Arc::new(bgra),
                        };
                        store_cached_thumb(path, &thumb);
                        thumb
                    })
            };
            if thumb.is_some() {
                self.enrich_thumb(path, thumb);
                changed = true;
            }
        }

        if media.kind == MediaKind::Video && asset.filmstrip.is_empty() {
            let strip = load_cached_filmstrip(path).unwrap_or_else(|| {
                let frames = ff::extract_filmstrip(path, media.duration, 6, 120, 68, hw_decode)
                    .unwrap_or_default();
                let strip: Vec<ImageBuf> = frames
                    .into_iter()
                    .map(|bgra| ImageBuf {
                        width: 120,
                        height: 68,
                        bgra: Arc::new(bgra),
                    })
                    .collect();
                if !strip.is_empty() {
                    store_cached_filmstrip(path, &strip);
                }
                strip
            });
            if !strip.is_empty() {
                self.enrich_strip(path, strip);
                changed = true;
            }
        }

        if media.has_usable_audio() && media.duration > 0.0 && !self.peaks.lock().contains_key(path)
        {
            if let Ok(wave) = ff::audio_waveform(path, media.duration, 4000, 0.02) {
                self.peaks.lock().insert(
                    path.to_path_buf(),
                    Arc::new(Peaks {
                        bin_secs: wave.bin_secs,
                        stereo: wave.stereo,
                        left: Arc::new(wave.left),
                        right: Arc::new(wave.right),
                    }),
                );
                changed = true;
            }
        }
        changed
    }

    fn enrich_thumb(&self, path: &Path, thumb: Option<ImageBuf>) {
        let mut map = self.map.lock();
        let Some(existing) = map.get(path) else {
            return;
        };
        let merged = Asset {
            media: existing.media.clone(),
            thumb: thumb.or_else(|| existing.thumb.clone()),
            filmstrip: existing.filmstrip.clone(),
        };
        map.insert(path.to_path_buf(), Arc::new(merged));
    }

    fn enrich_strip(&self, path: &Path, filmstrip: Vec<ImageBuf>) {
        let mut map = self.map.lock();
        let Some(existing) = map.get(path) else {
            return;
        };
        let merged = Asset {
            media: existing.media.clone(),
            thumb: existing.thumb.clone(),
            filmstrip,
        };
        map.insert(path.to_path_buf(), Arc::new(merged));
    }

    /// Probe and thumbnail a batch of files in parallel.
    pub fn load_batch(
        &self,
        paths: &[PathBuf],
        hw_decode: Option<Vec<String>>,
    ) -> Vec<(PathBuf, Result<Arc<Asset>, String>)> {
        let probed: Vec<(PathBuf, Result<Arc<Asset>, String>)> = paths
            .par_iter()
            .map(|path| {
                (
                    path.clone(),
                    self.probe_asset(path).map_err(|err| format!("{err:#}")),
                )
            })
            .collect();
        probed
            .par_iter()
            .filter(|(_, result)| result.is_ok())
            .for_each(|(path, _)| {
                self.cache_art(path, hw_decode.as_deref());
            });
        probed
    }

    /// A still image scaled for a target rectangle. `fit` decides cropping.
    pub fn still_fit(
        &self,
        path: &Path,
        width: u32,
        height: u32,
        fit: FitMode,
        filter: ScaleFilter,
    ) -> Option<Arc<ImageBuf>> {
        if width == 0 || height == 0 {
            return None;
        }
        let key = (path.to_path_buf(), width, height, fit as u8, filter as u8);
        if let Some(hit) = self.scaled.lock().get(&key) {
            return Some(hit);
        }
        // Decode on demand instead of holding every still in memory: the
        // decoded original is transient, only the draw-ready size is cached.
        let guard = STILL_DECODE.lock();
        let still = media::load_still(path).ok()?;
        let scaled = if fit == FitMode::Cover {
            resize_cover(&still, width, height, filter)
        } else {
            resize_exact(&still, width, height, filter)
        };
        drop(guard);
        let scaled = Arc::new(scaled);
        self.scaled.lock().insert(key, scaled.clone());
        Some(scaled)
    }
}

fn fit_thumb(still: &ImageBuf, width: u32, height: u32) -> ImageBuf {
    let scaled = resize_contain(still, width, height);
    let mut canvas = vec![0u8; (width as usize) * (height as usize) * 4];
    for px in canvas.chunks_exact_mut(4) {
        px[3] = 255;
    }
    let ox = (width.saturating_sub(scaled.width)) / 2;
    let oy = (height.saturating_sub(scaled.height)) / 2;
    for y in 0..scaled.height {
        let src_row = (y as usize) * scaled.width as usize * 4;
        let dst_row = ((y + oy) as usize * width as usize + ox as usize) * 4;
        let len = scaled.width as usize * 4;
        canvas[dst_row..dst_row + len].copy_from_slice(&scaled.bgra[src_row..src_row + len]);
    }
    ImageBuf {
        width,
        height,
        bgra: Arc::new(canvas),
    }
}

fn to_image(still: &ImageBuf) -> image::RgbaImage {
    image::RgbaImage::from_raw(still.width, still.height, still.bgra.as_ref().clone())
        .expect("image buffer size mismatch")
}

fn from_image(img: image::RgbaImage) -> ImageBuf {
    let (width, height) = img.dimensions();
    ImageBuf {
        width,
        height,
        bgra: Arc::new(img.into_raw()),
    }
}

pub fn resize_exact(still: &ImageBuf, width: u32, height: u32, filter: ScaleFilter) -> ImageBuf {
    if still.width == width && still.height == height {
        return still.clone();
    }
    let img = to_image(still);
    from_image(image::imageops::resize(
        &img,
        width.max(1),
        height.max(1),
        filter.image_filter(),
    ))
}

pub fn resize_contain(still: &ImageBuf, max_width: u32, max_height: u32) -> ImageBuf {
    if still.width == 0 || still.height == 0 {
        return still.clone();
    }
    let scale =
        (max_width as f32 / still.width as f32).min(max_height as f32 / still.height as f32);
    let width = ((still.width as f32 * scale).round() as u32).max(1);
    let height = ((still.height as f32 * scale).round() as u32).max(1);
    resize_exact(still, width, height, ScaleFilter::Bilinear)
}

pub fn resize_cover(still: &ImageBuf, width: u32, height: u32, filter: ScaleFilter) -> ImageBuf {
    if still.width == 0 || still.height == 0 {
        return resize_exact(still, width, height, filter);
    }
    let scale = (width as f32 / still.width as f32).max(height as f32 / still.height as f32);
    let scaled_w = ((still.width as f32 * scale).round() as u32).max(width.max(1));
    let scaled_h = ((still.height as f32 * scale).round() as u32).max(height.max(1));
    let scaled = resize_exact(still, scaled_w, scaled_h, filter);
    let img = to_image(&scaled);
    let ox = (scaled_w.saturating_sub(width)) / 2;
    let oy = (scaled_h.saturating_sub(height)) / 2;
    let cropped = image::imageops::crop_imm(&img, ox, oy, width.max(1), height.max(1)).to_image();
    from_image(cropped)
}

fn thumb_cache_path(path: &Path) -> Option<PathBuf> {
    let fingerprint = crate::dirs::file_fingerprint(path)?;
    let key = crate::dirs::hash_key(&fingerprint);
    Some(
        crate::dirs::cache_dir()
            .join("thumbs")
            .join(format!("{key:016x}.bin")),
    )
}

fn strip_cache_path(path: &Path) -> Option<PathBuf> {
    let fingerprint = crate::dirs::file_fingerprint(path)?;
    let key = crate::dirs::hash_key(&fingerprint);
    Some(
        crate::dirs::cache_dir()
            .join("thumbs")
            .join(format!("{key:016x}-strip.bin")),
    )
}

fn load_cached_filmstrip(path: &Path) -> Option<Vec<ImageBuf>> {
    let file = strip_cache_path(path)?;
    let bytes = std::fs::read(file).ok()?;
    if bytes.len() < 16 || &bytes[0..4] != b"QDS1" {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let count = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    if width != 120 || height != 68 || count == 0 || count > 12 {
        return None;
    }
    let frame_bytes = width as usize * height as usize * 4;
    let data = &bytes[16..];
    if data.len() != frame_bytes * count as usize {
        return None;
    }
    Some(
        data.chunks_exact(frame_bytes)
            .map(|frame| ImageBuf {
                width,
                height,
                bgra: Arc::new(frame.to_vec()),
            })
            .collect(),
    )
}

fn store_cached_filmstrip(path: &Path, strip: &[ImageBuf]) {
    let Some(file) = strip_cache_path(path) else {
        return;
    };
    let Some(first) = strip.first() else {
        return;
    };
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut bytes = Vec::with_capacity(16 + strip.len() * first.bgra.len());
    bytes.extend_from_slice(b"QDS1");
    bytes.extend_from_slice(&first.width.to_le_bytes());
    bytes.extend_from_slice(&first.height.to_le_bytes());
    bytes.extend_from_slice(&(strip.len() as u32).to_le_bytes());
    for frame in strip {
        bytes.extend_from_slice(&frame.bgra);
    }
    let _ = std::fs::write(file, bytes);
}

fn load_cached_thumb(path: &Path) -> Option<ImageBuf> {
    let file = thumb_cache_path(path)?;
    let bytes = std::fs::read(file).ok()?;
    if bytes.len() < 12 || &bytes[0..4] != b"QDTH" {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let data = &bytes[12..];
    if data.len() != (width as usize) * (height as usize) * 4 {
        return None;
    }
    Some(ImageBuf {
        width,
        height,
        bgra: Arc::new(data.to_vec()),
    })
}

fn store_cached_thumb(path: &Path, thumb: &ImageBuf) {
    let Some(file) = thumb_cache_path(path) else {
        return;
    };
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut bytes = Vec::with_capacity(12 + thumb.bgra.len());
    bytes.extend_from_slice(b"QDTH");
    bytes.extend_from_slice(&thumb.width.to_le_bytes());
    bytes.extend_from_slice(&thumb.height.to_le_bytes());
    bytes.extend_from_slice(&thumb.bgra);
    let _ = std::fs::write(file, bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_png(path: &Path, width: u32, height: u32) {
        let mut img = image::RgbaImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        img.save(path).unwrap();
    }

    #[test]
    fn still_cache_is_budgeted_and_reuses_frames() {
        let dir = std::env::temp_dir().join("qdit-stream-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cache-budget.png");
        write_png(&path, 640, 480);

        let assets = AssetCache::new();
        assets.insert(Asset {
            media: MediaAsset {
                path: path.clone(),
                name: "cache-budget.png".into(),
                kind: MediaKind::Image,
                duration: 0.0,
                width: 640,
                height: 480,
                fps: 30.0,
                has_video: false,
                has_audio: false,
                sample_rate: 0,
                channels: 0,
                video_codec: String::new(),
                audio_codec: String::new(),
                bitrate: 0,
            },
            thumb: None,
            filmstrip: Vec::new(),
        });
        // Many differently sized requests must not grow without bound.
        for size in 64..320u32 {
            let frame = assets
                .still_fit(
                    &path,
                    size,
                    size / 2 * 2,
                    FitMode::Contain,
                    ScaleFilter::Bilinear,
                )
                .expect("still");
            assert_eq!(frame.width, size);
        }
        assert!(
            assets.scaled_bytes() <= SCALED_BUDGET,
            "still cache grew to {} bytes",
            assets.scaled_bytes()
        );
        // A repeated request is served from the cache instead of re-decoding.
        let a = assets
            .still_fit(&path, 160, 90, FitMode::Contain, ScaleFilter::Bilinear)
            .unwrap();
        let b = assets
            .still_fit(&path, 160, 90, FitMode::Contain, ScaleFilter::Bilinear)
            .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        // The decoded full-size picture is not retained per asset.
        let asset = assets.get(&path).unwrap();
        assert!(asset.thumb.is_none());
    }

    #[test]
    fn remove_drops_the_asset_and_its_draw_cache() {
        let dir = std::env::temp_dir().join("qdit-stream-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("remove-me.png");
        write_png(&path, 160, 90);
        let assets = AssetCache::new();
        assets.insert(Asset {
            media: MediaAsset {
                path: path.clone(),
                name: "remove-me.png".into(),
                kind: MediaKind::Image,
                duration: 0.0,
                width: 160,
                height: 90,
                fps: 30.0,
                has_video: false,
                has_audio: false,
                sample_rate: 0,
                channels: 0,
                video_codec: String::new(),
                audio_codec: String::new(),
                bitrate: 0,
            },
            thumb: None,
            filmstrip: Vec::new(),
        });
        assets
            .still_fit(&path, 80, 45, FitMode::Contain, ScaleFilter::Bilinear)
            .unwrap();
        assert!(assets.get(&path).is_some());
        assert!(assets.scaled_bytes() > 0);
        assets.remove(&path);
        assert!(assets.get(&path).is_none());
        assert_eq!(assets.scaled_bytes(), 0);
    }

    #[test]
    fn footprints_report_cached_bytes_and_file_size() {
        let dir = std::env::temp_dir().join("qdit-stream-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("footprint.png");
        write_png(&path, 200, 120);
        let assets = AssetCache::new();
        assets.insert(Asset {
            media: MediaAsset {
                path: path.clone(),
                name: "footprint.png".into(),
                kind: MediaKind::Image,
                duration: 0.0,
                width: 200,
                height: 120,
                fps: 30.0,
                has_video: false,
                has_audio: false,
                sample_rate: 0,
                channels: 0,
                video_codec: String::new(),
                audio_codec: String::new(),
                bitrate: 0,
            },
            thumb: None,
            filmstrip: Vec::new(),
        });
        assets
            .still_fit(&path, 320, 180, FitMode::Contain, ScaleFilter::Bilinear)
            .unwrap();
        let footprints = assets.footprints();
        assert_eq!(footprints.len(), 1);
        let entry = &footprints[0];
        assert_eq!(entry.name, "footprint.png");
        // The resized still is the cached data for an image asset.
        assert_eq!(entry.cached, 320 * 180 * 4);
        assert_eq!(entry.file, std::fs::metadata(&path).unwrap().len());
        assert!(entry.file > 0);
    }
}
