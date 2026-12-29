//! In-terminal inline image/screenshot rendering (Kitty graphics protocol & iTerm2 OSC 1337).
//!
//! Mirrors Pi's inline image behavior:
//! - Auto-detects terminal image capabilities (Kitty, Ghostty, `WezTerm`, Warp, Rio, Rex, Orca,
//!   Konsole, iTerm2, Tabby, Hyper, Mintty, Bobcat), while staying disabled inside multiplexers
//!   (`tmux`, `screen`, `zellij`) unless explicitly overridden via config or `PI_IMAGE_PROTOCOL`.
//! - Decodes PNG, JPEG, GIF, WebP, BMP, TIFF, ICO, and PNM images, normalizes oversized
//!   screenshots to crisp terminal pixel dimensions, and preserves true pixel aspect ratios using
//!   `TIOCGWINSZ` cell metrics so images never stretch.
//! - Crops images vertically when partially scrolled past the top or bottom of the transcript
//!   viewport so they never overlap the editor, pickers, dialogs, or footer.
//! - Reuses uploaded Kitty image IDs (`a=t` + `a=p`) for flicker-free, low-bandwidth scrolling.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat};
use hux_core::ImageAttachment;
use hux_core::config::expand_tilde;
use ratatui::layout::Rect;
use serde_json::Value;

use crate::selection::encode_base64;

/// Default inline image width in terminal columns (matches Pi's `terminal.imageWidthCells = 60`).
pub const DEFAULT_IMAGE_WIDTH_CELLS: u16 = 60;
/// Maximum height in terminal rows reserved for a single inline image.
pub const MAX_IMAGE_HEIGHT_ROWS: u16 = 24;
/// Maximum pixel dimension (width or height) kept in the working decoded image cache.
const MAX_WORKING_IMAGE_PX: u32 = 1200;
/// Maximum file size (in bytes) read from disk for inline terminal rendering (32 MiB).
const MAX_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum number of decoded images held in memory.
const MAX_CACHED_IMAGES: usize = 32;
/// Maximum number of cropped PNG slices held in memory.
const MAX_CACHED_CROPS: usize = 64;
/// Kitty graphics protocol payload chunk size (must be <= 4096 and a multiple of 4).
const KITTY_CHUNK_SIZE: usize = 4096;
/// Starting Kitty image ID range for temporary cropped image placements.
const KITTY_TEMP_ID_BASE: u32 = 1_000_000;

/// Supported inline terminal graphics protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageProtocol {
    /// Terminal does not support inline images (or image rendering is disabled).
    #[default]
    None,
    /// Kitty graphics protocol (`APC G ... ST`).
    ///
    /// When `direct_only` is `true` (e.g. Konsole), images are sent with direct `a=T` instead of
    /// split `a=t` + `a=p` placement commands.
    Kitty { direct_only: bool },
    /// iTerm2 inline images protocol (`OSC 1337 ; File=... BEL`).
    ITerm2,
}

impl ImageProtocol {
    /// Returns `true` when inline terminal image rendering is supported.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Human-readable label shown in `/settings`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Kitty { .. } => "kitty",
            Self::ITerm2 => "iterm2",
        }
    }
}

/// Resolve the active terminal image protocol from config, Pi `settings.json`, environment
/// overrides (`HUX_IMAGE_PROTOCOL` / `PI_IMAGE_PROTOCOL`), and terminal auto-detection.
#[must_use]
pub fn resolve_image_protocol(
    config_override: Option<&str>,
    pi_setting: Option<&str>,
) -> ImageProtocol {
    resolve_image_protocol_with_env(config_override, pi_setting, |key| std::env::var(key).ok())
}

/// Pure testable variant of [`resolve_image_protocol`] using an injected environment lookup.
#[must_use]
pub fn resolve_image_protocol_with_env(
    config_override: Option<&str>,
    pi_setting: Option<&str>,
    get_env: impl Fn(&str) -> Option<String>,
) -> ImageProtocol {
    if let Some(proto) = config_override.and_then(parse_protocol_override) {
        return proto;
    }
    if let Some(proto) = pi_setting.and_then(parse_protocol_override) {
        return proto;
    }
    if let Some(val) = get_env("HUX_IMAGE_PROTOCOL")
        && let Some(proto) = parse_protocol_override(&val)
    {
        return proto;
    }
    if let Some(val) = get_env("PI_IMAGE_PROTOCOL")
        && let Some(proto) = parse_protocol_override(&val)
    {
        return proto;
    }

    detect_terminal_image_protocol(get_env)
}

fn parse_protocol_override(raw: &str) -> Option<ImageProtocol> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "kitty" => Some(ImageProtocol::Kitty { direct_only: false }),
        "iterm2" | "iterm" => Some(ImageProtocol::ITerm2),
        "none" | "false" | "off" | "0" => Some(ImageProtocol::None),
        _ => None,
    }
}

fn env_nonempty(get_env: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    get_env(key).is_some_and(|v| !v.trim().is_empty())
}

fn detect_terminal_image_protocol(get_env: impl Fn(&str) -> Option<String>) -> ImageProtocol {
    // Multiplexers generally strip or misplace direct graphics escapes unless explicitly forced.
    if env_nonempty(&get_env, "TMUX")
        || env_nonempty(&get_env, "STY")
        || env_nonempty(&get_env, "ZELLIJ")
    {
        return ImageProtocol::None;
    }

    if let Some(capability) = get_env("KEEL_IMAGE_PROTOCOL") {
        return parse_protocol_override(&capability).unwrap_or(ImageProtocol::None);
    }
    let term = get_env("TERM").unwrap_or_default().to_ascii_lowercase();
    let term_program = get_env("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();

    if get_env("ORCA_IMAGE_PROTOCOL").is_some_and(|v| v.trim().eq_ignore_ascii_case("kitty")) {
        return ImageProtocol::Kitty { direct_only: false };
    }

    if env_nonempty(&get_env, "KITTY_WINDOW_ID") || term.contains("kitty") {
        return ImageProtocol::Kitty { direct_only: false };
    }

    if env_nonempty(&get_env, "GHOSTTY_RESOURCES_DIR")
        || term_program == "ghostty"
        || term == "xterm-ghostty"
    {
        return ImageProtocol::Kitty { direct_only: false };
    }

    if term_program == "wezterm"
        || env_nonempty(&get_env, "WEZTERM_EXECUTABLE")
        || env_nonempty(&get_env, "WEZTERM_PANE")
    {
        return ImageProtocol::Kitty { direct_only: false };
    }

    if matches!(term_program.as_str(), "warpterminal" | "rio" | "rex") {
        return ImageProtocol::Kitty { direct_only: false };
    }

    if env_nonempty(&get_env, "KONSOLE_VERSION") {
        return ImageProtocol::Kitty { direct_only: true };
    }

    if term_program == "iterm.app"
        || env_nonempty(&get_env, "ITERM_SESSION_ID")
        || matches!(
            term_program.as_str(),
            "tabby" | "hyper" | "mintty" | "bobcat"
        )
    {
        return ImageProtocol::ITerm2;
    }

    ImageProtocol::None
}

/// Terminal cell pixel dimensions used to map image aspect ratios to cell grids without stretching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellMetrics {
    pub width_px: u16,
    pub height_px: u16,
}

impl Default for CellMetrics {
    fn default() -> Self {
        // Matches Pi's default 1:2 cell aspect ratio when TIOCGWINSZ pixel size is unavailable.
        Self {
            width_px: 9,
            height_px: 18,
        }
    }
}

impl CellMetrics {
    /// Query pixel cell dimensions via `TIOCGWINSZ`, falling back to `9x18` when unavailable.
    #[must_use]
    pub fn query_terminal() -> Self {
        if let Ok(ws) = crossterm::terminal::window_size()
            && ws.width > 0
            && ws.height > 0
            && ws.columns > 0
            && ws.rows > 0
        {
            let width_px = (ws.width / ws.columns).clamp(4, 64);
            let height_px = (ws.height / ws.rows).clamp(8, 128);
            return Self {
                width_px,
                height_px,
            };
        }
        Self::default()
    }
}

/// Compute `(cols, rows)` for an image of pixel dimensions `(orig_w, orig_h)` inside
/// `(max_cols, max_rows)` cells while preserving exact aspect ratio and preventing vertical
/// overflow when rendered with Kitty `c=<cols>` (height auto-calculated by the terminal).
#[must_use]
pub fn compute_image_geometry(
    orig_w: u32,
    orig_h: u32,
    cell: CellMetrics,
    max_cols: u16,
    max_rows: u16,
) -> (u16, u16) {
    let w = f64::from(orig_w.max(1));
    let h = f64::from(orig_h.max(1));
    let cell_w = f64::from(cell.width_px.max(1));
    let cell_h = f64::from(cell.height_px.max(1));
    let max_c = f64::from(max_cols.max(1));
    let max_r = f64::from(max_rows.max(1));

    let max_px_w = max_c * cell_w;
    let max_px_h = max_r * cell_h;

    // Never upscale tiny icons past their 1:1 native pixel dimensions.
    let scale = (max_px_w / w).min(max_px_h / h).min(1.0);
    let mut cols = ((w * scale) / cell_w).floor().max(1.0).min(max_c);
    let mut rendered_px_h = (cols * cell_w) * (h / w);

    // Ensure Kitty auto-height at `c = cols` never exceeds `max_rows` cells.
    while cols > 1.0 && rendered_px_h > max_px_h + 0.5 {
        cols -= 1.0;
        rendered_px_h = (cols * cell_w) * (h / w);
    }

    let rows = (rendered_px_h / cell_h).ceil().clamp(1.0, max_r);
    (cols as u16, rows as u16)
}

/// Decoded and terminal-ready image cached in memory.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub cache_key: String,
    pub orig_width: u32,
    pub orig_height: u32,
    working: DynamicImage,
    full_png: Vec<u8>,
}

impl DecodedImage {
    /// Captions belong to the current tool call: identical pixels can have different names.
    pub fn fallback_caption(&self, path: Option<&Path>, mime_type: &str) -> String {
        let info = format!("{mime_type} {}x{}", self.orig_width, self.orig_height);
        match path.and_then(Path::file_name).and_then(|n| n.to_str()) {
            Some(name) => format!("[Image: {name} ({info})]"),
            None => format!("[Image: {info}]"),
        }
    }

    /// Raw PNG bytes for the uncropped terminal-sized image.
    #[must_use]
    pub fn full_png_bytes(&self) -> &[u8] {
        &self.full_png
    }
}

#[derive(Debug, Clone)]
enum CachedEntry {
    Loaded(Arc<DecodedImage>),
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CropKey {
    cache_key: String,
    y_px: u32,
    h_px: u32,
}

/// Bounded in-memory cache of decoded images and cropped PNG slices.
#[derive(Debug, Default)]
pub struct ImageCache {
    entries: HashMap<String, CachedEntry>,
    order: VecDeque<String>,
    crops: HashMap<CropKey, Vec<u8>>,
    crop_order: VecDeque<CropKey>,
    path_lookups: Vec<(PathBuf, Option<FileStamp>)>,
}

/// Size and modification time of an image file, used to tell whether a file
/// changed without reading or decoding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    mtime_nanos: u128,
}

/// Stamp of a loadable image file, or `None` if it is missing, empty or too big.
#[must_use]
pub fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some(FileStamp {
        len: meta.len(),
        mtime_nanos,
    })
}

impl ImageCache {
    /// Take the files `load_path` looked up since the last call. A file can
    /// appear or change on disk at any time, so a layout that looked one up
    /// must be checked again later; the stamps say whether it changed.
    pub fn take_path_lookups(&mut self) -> Vec<(PathBuf, Option<FileStamp>)> {
        std::mem::take(&mut self.path_lookups)
    }

    /// Load (or retrieve from cache) a local image file on disk.
    pub fn load_path(&mut self, path: &Path) -> Option<Arc<DecodedImage>> {
        let stamp = file_stamp(path);
        self.path_lookups.push((path.to_path_buf(), stamp));
        let FileStamp { len, mtime_nanos } = stamp?;
        let cache_key = format!("file:{}:{len}:{mtime_nanos}", path.display());

        if let Some(entry) = self.entries.get(&cache_key) {
            return match entry {
                CachedEntry::Loaded(img) => Some(Arc::clone(img)),
                CachedEntry::Failed => None,
            };
        }

        let loaded = std::fs::read(path)
            .ok()
            .and_then(|bytes| decode_image_bytes(&bytes, cache_key.clone()));

        self.insert_entry(cache_key, loaded)
    }

    /// Load (or retrieve from cache) an embedded base64 image attachment from a tool call.
    pub fn load_attachment(&mut self, attachment: &ImageAttachment) -> Option<Arc<DecodedImage>> {
        if attachment.data.len() as u64 > MAX_IMAGE_FILE_BYTES.div_ceil(3) * 4 {
            return None;
        }
        let hash = fnv1a_64_attachment(attachment);
        let cache_key = format!("att:{hash:016x}:{}", attachment.data.len());

        if let Some(entry) = self.entries.get(&cache_key) {
            return match entry {
                CachedEntry::Loaded(img) => Some(Arc::clone(img)),
                CachedEntry::Failed => None,
            };
        }

        let loaded = decode_base64(&attachment.data)
            .and_then(|bytes| decode_image_bytes(&bytes, cache_key.clone()));

        self.insert_entry(cache_key, loaded)
    }

    /// Look up an already-loaded image by its cache key.
    #[must_use]
    pub fn get(&self, cache_key: &str) -> Option<Arc<DecodedImage>> {
        match self.entries.get(cache_key) {
            Some(CachedEntry::Loaded(img)) => Some(Arc::clone(img)),
            _ => None,
        }
    }

    /// Return PNG bytes for the visible vertical slice of a cached image.
    pub fn png_for_placement(&mut self, placement: &ImagePlacement) -> Option<Vec<u8>> {
        let img = self.get(&placement.cache_key)?;
        if placement.crop_top_rows == 0 && placement.crop_bottom_rows == 0 {
            return Some(img.full_png.clone());
        }
        let total_rows = u32::from(placement.total_rows.max(1));
        let vis_start = u32::from(placement.crop_top_rows);
        let vis_end = total_rows.saturating_sub(u32::from(placement.crop_bottom_rows));
        if vis_start >= vis_end {
            return None;
        }

        let (w, h) = img.working.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        let y0 = ((u64::from(h) * u64::from(vis_start)) / u64::from(total_rows)) as u32;
        let y1 = ((u64::from(h) * u64::from(vis_end)).div_ceil(u64::from(total_rows))) as u32;
        let y0 = y0.min(h.saturating_sub(1));
        let y1 = y1.clamp(y0 + 1, h);
        let crop_h = y1 - y0;

        let crop_key = CropKey {
            cache_key: placement.cache_key.clone(),
            y_px: y0,
            h_px: crop_h,
        };
        if let Some(bytes) = self.crops.get(&crop_key) {
            return Some(bytes.clone());
        }

        let cropped = img.working.crop_imm(0, y0, w, crop_h);
        let bytes = encode_png(&cropped)?;

        if self.crops.len() >= MAX_CACHED_CROPS
            && let Some(oldest) = self.crop_order.pop_front()
        {
            self.crops.remove(&oldest);
        }
        self.crops.insert(crop_key.clone(), bytes.clone());
        self.crop_order.push_back(crop_key);
        Some(bytes)
    }

    fn insert_entry(
        &mut self,
        cache_key: String,
        loaded: Option<DecodedImage>,
    ) -> Option<Arc<DecodedImage>> {
        if self.entries.len() >= MAX_CACHED_IMAGES
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
            self.crops.retain(|k, _| k.cache_key != oldest);
            self.crop_order.retain(|k| k.cache_key != oldest);
        }
        self.order.push_back(cache_key.clone());
        if let Some(img) = loaded {
            let arc = Arc::new(img);
            self.entries
                .insert(cache_key, CachedEntry::Loaded(Arc::clone(&arc)));
            Some(arc)
        } else {
            self.entries.insert(cache_key, CachedEntry::Failed);
            None
        }
    }
}

fn decode_image_bytes(bytes: &[u8], cache_key: String) -> Option<DecodedImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let (orig_width, orig_height) = decoded.dimensions();
    if orig_width == 0 || orig_height == 0 {
        return None;
    }

    let working = if orig_width > MAX_WORKING_IMAGE_PX || orig_height > MAX_WORKING_IMAGE_PX {
        decoded.resize(
            MAX_WORKING_IMAGE_PX,
            MAX_WORKING_IMAGE_PX,
            FilterType::Triangle,
        )
    } else {
        decoded
    };
    let full_png = encode_png(&working)?;
    Some(DecodedImage {
        cache_key,
        orig_width,
        orig_height,
        working,
        full_png,
    })
}

fn encode_png(img: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

fn fnv1a_64_attachment(att: &ImageAttachment) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in att.mime_type.as_bytes().iter().chain(att.data.as_bytes()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Screen placement for one visible inline image collected during a Ratatui frame render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePlacement {
    pub cache_key: String,
    /// Exact visible cell rectangle inside `transcript_area`.
    pub screen_rect: Rect,
    /// Full uncropped row height reserved in the transcript.
    pub total_rows: u16,
    /// Number of rows clipped above `transcript_area.top()`.
    pub crop_top_rows: u16,
    /// Number of rows clipped below `transcript_area.bottom()`.
    pub crop_bottom_rows: u16,
    /// Target column width passed to the graphics protocol (`<= screen_rect.width`).
    pub cols: u16,
}

/// Reconciles inline terminal graphics after each Ratatui frame draw.
#[derive(Debug, Default)]
pub struct ImagePresenter {
    protocol: ImageProtocol,
    next_kitty_id: u32,
    uploaded_kitty_ids: HashMap<String, u32>,
    active_temp_ids: Vec<u32>,
    last_placements: Vec<ImagePlacement>,
    force_redraw: bool,
}

impl ImagePresenter {
    #[must_use]
    pub fn new(protocol: ImageProtocol) -> Self {
        Self {
            protocol,
            next_kitty_id: 1,
            uploaded_kitty_ids: HashMap::new(),
            active_temp_ids: Vec::new(),
            last_placements: Vec::new(),
            force_redraw: false,
        }
    }

    #[must_use]
    pub const fn protocol(&self) -> ImageProtocol {
        self.protocol
    }

    pub fn set_protocol(&mut self, protocol: ImageProtocol) {
        if self.protocol != protocol {
            self.protocol = protocol;
            self.uploaded_kitty_ids.clear();
            self.active_temp_ids.clear();
            self.last_placements.clear();
            self.force_redraw = true;
        }
    }

    /// Force graphics to be re-emitted on the next frame (e.g. after resize, external editor, or
    /// when Ratatui rewrote cells intersecting an existing image).
    pub fn mark_dirty(&mut self) {
        self.force_redraw = true;
    }

    /// Returns `true` when iTerm2 had previous inline images whose layout changed and needs a
    /// full Ratatui cell redraw to wipe stale image pixels before drawing new ones.
    #[must_use]
    pub fn needs_iterm2_clear(&self, next: &[ImagePlacement]) -> bool {
        self.protocol == ImageProtocol::ITerm2
            && !self.last_placements.is_empty()
            && (self.force_redraw || self.last_placements != next)
    }

    /// Delete all active terminal images and free uploaded Kitty image memory (used on TUI exit
    /// and before launching an external editor).
    pub fn clear_all<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if matches!(self.protocol, ImageProtocol::Kitty { .. }) {
            write_kitty_delete_all(out)?;
            out.flush()?;
        }
        self.uploaded_kitty_ids.clear();
        self.active_temp_ids.clear();
        self.last_placements.clear();
        self.force_redraw = true;
        Ok(())
    }

    /// Synchronize terminal graphics with `placements` after Ratatui has finished flushing text.
    pub fn sync_placements<W: Write>(
        &mut self,
        out: &mut W,
        placements: &[ImagePlacement],
        cache: &mut ImageCache,
    ) -> io::Result<()> {
        if !self.protocol.is_supported() {
            self.last_placements.clear();
            self.force_redraw = false;
            return Ok(());
        }

        if !self.force_redraw && self.last_placements == placements {
            return Ok(());
        }

        if placements.is_empty()
            && self.last_placements.is_empty()
            && self.active_temp_ids.is_empty()
        {
            self.force_redraw = false;
            return Ok(());
        }

        match self.protocol {
            ImageProtocol::None => {}
            ImageProtocol::Kitty { direct_only } => {
                self.sync_kitty(out, placements, cache, direct_only)?;
            }
            ImageProtocol::ITerm2 => {
                Self::sync_iterm2(out, placements, cache)?;
            }
        }

        self.last_placements = placements.to_vec();
        self.force_redraw = false;
        Ok(())
    }

    fn sync_kitty<W: Write>(
        &mut self,
        out: &mut W,
        placements: &[ImagePlacement],
        cache: &mut ImageCache,
        direct_only: bool,
    ) -> io::Result<()> {
        // Save cursor before manipulating graphics so Ratatui's cursor state stays clean.
        out.write_all(b"\x1b7")?;

        if direct_only {
            write_kitty_delete_all(out)?;
        } else {
            write_kitty_delete_visible(out)?;
            // Do not reuse IDs for images the terminal may have evicted
            // while they were off screen. Keep uploads across visible moves.
            let mut expired = Vec::new();
            self.uploaded_kitty_ids.retain(|key, id| {
                let visible = placements.iter().any(|p| p.cache_key == *key);
                if !visible { expired.push(*id); }
                visible
            });
            for id in expired {
                write_kitty_delete_id(out, id)?;
            }
            for temp_id in self.active_temp_ids.drain(..) {
                write_kitty_delete_id(out, temp_id)?;
            }
        }

        for (idx, placement) in placements.iter().enumerate() {
            if placement.screen_rect.width == 0 || placement.screen_rect.height == 0 {
                continue;
            }
            let is_cropped = placement.crop_top_rows > 0 || placement.crop_bottom_rows > 0;

            if !direct_only && !is_cropped {
                let kitty_id = if let Some(&id) = self.uploaded_kitty_ids.get(&placement.cache_key)
                {
                    id
                } else {
                    let Some(img) = cache.get(&placement.cache_key) else {
                        continue;
                    };
                    let id = self.next_kitty_id;
                    self.next_kitty_id = self.next_kitty_id.wrapping_add(1).max(1);
                    if self.next_kitty_id >= KITTY_TEMP_ID_BASE {
                        self.next_kitty_id = 1;
                    }
                    write_kitty_transmit(out, id, img.full_png_bytes())?;
                    self.uploaded_kitty_ids
                        .insert(placement.cache_key.clone(), id);
                    id
                };
                let pid = (idx as u32) + 1;
                write_kitty_place(
                    out,
                    kitty_id,
                    pid,
                    placement.screen_rect.x,
                    placement.screen_rect.y,
                    placement.cols,
                )?;
            } else {
                let Some(png_bytes) = cache.png_for_placement(placement) else {
                    continue;
                };
                let temp_id = if direct_only {
                    None
                } else {
                    let id = KITTY_TEMP_ID_BASE + (idx as u32) + 1;
                    self.active_temp_ids.push(id);
                    Some(id)
                };
                write_kitty_transmit_and_display(
                    out,
                    temp_id,
                    placement.screen_rect.x,
                    placement.screen_rect.y,
                    placement.cols,
                    &png_bytes,
                )?;
            }
        }

        out.write_all(b"\x1b8")?;
        out.flush()
    }

    fn sync_iterm2<W: Write>(
        out: &mut W,
        placements: &[ImagePlacement],
        cache: &mut ImageCache,
    ) -> io::Result<()> {
        if placements.is_empty() {
            return Ok(());
        }
        out.write_all(b"\x1b7")?;
        for placement in placements {
            if placement.screen_rect.width == 0 || placement.screen_rect.height == 0 {
                continue;
            }
            let Some(png_bytes) = cache.png_for_placement(placement) else {
                continue;
            };
            write_iterm2_image(
                out,
                placement.screen_rect.x,
                placement.screen_rect.y,
                placement.cols,
                placement.screen_rect.height,
                &png_bytes,
            )?;
        }
        out.write_all(b"\x1b8")?;
        out.flush()
    }
}

/// Emit Kitty `a=d,d=a,q=2` to remove all visible placements while keeping uploaded image data.
pub fn write_kitty_delete_visible<W: Write>(out: &mut W) -> io::Result<()> {
    out.write_all(b"\x1b_Ga=d,d=a,q=2\x1b\\")
}

/// Emit Kitty `a=d,d=I,i=<id>,q=2` to remove a placement and free its stored image data.
pub fn write_kitty_delete_id<W: Write>(out: &mut W, id: u32) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

/// Emit Kitty `a=d,d=A,q=2` to remove all visible placements and free all stored image data.
pub fn write_kitty_delete_all<W: Write>(out: &mut W) -> io::Result<()> {
    out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")
}

/// Transmit PNG bytes into Kitty terminal memory under image ID `id` (`a=t,f=100,q=2`).
pub fn write_kitty_transmit<W: Write>(out: &mut W, id: u32, png_bytes: &[u8]) -> io::Result<()> {
    let encoded = encode_base64(png_bytes);
    write_kitty_chunked(out, &format!("a=t,f=100,i={id},q=2"), &encoded)
}

/// Place a previously transmitted Kitty image at 0-based `(col, row)` with width `cols`.
///
/// Omits `r=` so the terminal preserves the exact pixel aspect ratio without stretching.
pub fn write_kitty_place<W: Write>(
    out: &mut W,
    id: u32,
    placement_id: u32,
    col: u16,
    row: u16,
    cols: u16,
) -> io::Result<()> {
    write!(
        out,
        "\x1b[{};{}H\x1b_Ga=p,i={id},p={placement_id},c={cols},C=1,q=2\x1b\\",
        row + 1,
        col + 1
    )
}

/// Transmit and display PNG bytes directly at 0-based `(col, row)` (`a=T,f=100,C=1,q=2`).
pub fn write_kitty_transmit_and_display<W: Write>(
    out: &mut W,
    opt_id: Option<u32>,
    col: u16,
    row: u16,
    cols: u16,
    png_bytes: &[u8],
) -> io::Result<()> {
    write!(out, "\x1b[{};{}H", row + 1, col + 1)?;
    let encoded = encode_base64(png_bytes);
    let header = match opt_id {
        Some(id) => format!("a=T,f=100,i={id},c={cols},C=1,q=2"),
        None => format!("a=T,f=100,c={cols},C=1,q=2"),
    };
    write_kitty_chunked(out, &header, &encoded)
}

fn write_kitty_chunked<W: Write>(out: &mut W, first_header: &str, encoded: &str) -> io::Result<()> {
    let bytes = encoded.as_bytes();
    if bytes.len() <= KITTY_CHUNK_SIZE {
        write!(out, "\x1b_G{first_header};{encoded}\x1b\\")?;
        return Ok(());
    }
    let mut offset = 0usize;
    let mut first = true;
    while offset < bytes.len() {
        let end = (offset + KITTY_CHUNK_SIZE).min(bytes.len());
        let more = usize::from(end < bytes.len());
        let chunk = &encoded[offset..end];
        if first {
            write!(out, "\x1b_G{first_header},m={more};{chunk}\x1b\\")?;
            first = false;
        } else {
            write!(out, "\x1b_Gm={more};{chunk}\x1b\\")?;
        }
        offset = end;
    }
    Ok(())
}

/// Emit an iTerm2 inline image (`OSC 1337`) at 0-based `(col, row)` with `size=` metadata.
pub fn write_iterm2_image<W: Write>(
    out: &mut W,
    col: u16,
    row: u16,
    cols: u16,
    rows: u16,
    png_bytes: &[u8],
) -> io::Result<()> {
    let encoded = encode_base64(png_bytes);
    write!(
        out,
        "\x1b[{};{}H\x1b]1337;File=inline=1;size={};width={cols};height={rows};preserveAspectRatio=1:{encoded}\x07",
        row + 1,
        col + 1,
        png_bytes.len()
    )
}

/// Returns `true` when `path` has a raster image file extension supported by the decoder.
#[must_use]
pub fn is_supported_raster_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "tif"
            | "tiff"
            | "ico"
            | "ppm"
            | "pgm"
            | "pbm"
    )
}

/// Extract existing local raster image paths referenced anywhere in `text` (user prompts, etc.).
///
/// Supports absolute paths (`/home/user/shot.png`), tilde paths (`~/shot.png`), relative paths
/// resolved against `cwd`, `@path` mentions, `file://` URIs, quoted paths with spaces, and
/// backslash-escaped spaces.
#[must_use]
pub fn extract_image_paths_from_text(text: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    for candidate in tokenize_path_candidates(text) {
        if let Some(resolved) = resolve_local_image_path(&candidate, cwd) {
            let dedup_key = std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
            if seen.insert(dedup_key) {
                results.push(resolved);
            }
        }
    }

    results
}

/// Extract existing local raster image paths from Markdown `![alt](target)` syntax in a single line.
#[must_use]
pub fn extract_markdown_image_paths(line: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = line;

    while let Some(bang_idx) = rest.find("![") {
        let after_bang = &rest[bang_idx + 2..];
        let Some(close_bracket) = after_bang.find("](") else {
            rest = after_bang;
            continue;
        };
        let after_paren = &after_bang[close_bracket + 2..];
        let Some(close_paren) = after_paren.find(')') else {
            break;
        };
        let raw_target = after_paren[..close_paren].trim();
        let target = if let Some(inner) = raw_target
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))
        {
            inner
        } else {
            // Strip optional Markdown title: `path.png "title"`
            raw_target
                .split_once(char::is_whitespace)
                .map_or(raw_target, |(p, _)| p)
        };
        if let Some(resolved) = resolve_local_image_path(target, cwd) {
            let dedup_key = std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
            if seen.insert(dedup_key) {
                results.push(resolved);
            }
        }
        rest = &after_paren[close_paren + 1..];
    }

    results
}

/// Extract a local image file path from an image-reading tool call's input (`read`, `read_file`,
/// `view_image`, `imageView`).
#[must_use]
pub fn extract_tool_input_image_path(
    title: &str,
    kind: Option<&str>,
    input: Option<&Value>,
    cwd: &Path,
) -> Option<PathBuf> {
    let tool_key = kind.unwrap_or(title).to_ascii_lowercase();
    let is_image_reader = matches!(
        tool_key.as_str(),
        "read" | "read_file" | "view_image" | "imageview"
    );
    if !is_image_reader {
        return None;
    }
    let raw_path = input
        .and_then(|v| {
            v.get("path")
                .or_else(|| v.get("file_path"))
                .and_then(Value::as_str)
        })
        .or_else(|| (tool_key == "imageview").then_some(title))?;

    resolve_local_image_path(raw_path, cwd)
}

fn resolve_local_image_path(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '<' | '>'));
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
    {
        return None;
    }

    let stripped = trimmed.strip_prefix('@').unwrap_or(trimmed);
    let cleaned = if let Some(file_uri) = stripped.strip_prefix("file://") {
        let path_part = file_uri.strip_prefix("localhost").unwrap_or(file_uri);
        percent_decode(path_part)
    } else {
        unescape_shell_spaces(stripped)
    };

    // Try exact path first, then progressively strip trailing sentence punctuation.
    let mut candidate = cleaned.as_str();
    loop {
        if !candidate.is_empty() {
            let expanded = expand_tilde(Path::new(candidate));
            let resolved = if expanded.is_absolute() {
                expanded
            } else {
                cwd.join(expanded)
            };
            if is_supported_raster_extension(&resolved) && resolved.is_file() {
                return Some(resolved);
            }
        }
        let next = candidate.trim_end_matches(|c: char| {
            matches!(
                c,
                ',' | '.' | ';' | ':' | ')' | ']' | '}' | '?' | '!' | '"' | '\'' | '`'
            )
        });
        if next.len() == candidate.len() {
            break;
        }
        candidate = next;
    }
    None
}

fn tokenize_path_candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0usize;

    while i < len {
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        if chars[i] == '\'' || chars[i] == '"' {
            let quote = chars[i];
            i += 1;
            let start = i;
            while i < len && chars[i] != quote {
                i += 1;
            }
            let slice: String = chars[start..i].iter().collect();
            if !slice.is_empty() {
                out.push(slice);
            }
            if i < len {
                i += 1;
            }
            continue;
        }

        let mut token = String::new();
        while i < len {
            if chars[i] == '\\' && i + 1 < len && chars[i + 1] == ' ' {
                token.push(' ');
                i += 2;
                continue;
            }
            if chars[i].is_whitespace() {
                break;
            }
            token.push(chars[i]);
            i += 1;
        }
        if !token.is_empty() {
            out.push(token);
        }
    }

    out
}

fn unescape_shell_spaces(s: &str) -> String {
    s.replace("\\ ", " ")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Standard Base64 decoder (ignores ASCII whitespace and handles `=` padding).
#[must_use]
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity((input.len() * 3) / 4);
    let mut vals = [0u8; 4];
    let mut count = 0usize;
    let mut pad = 0usize;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            vals[count] = 0;
            count += 1;
        } else {
            if pad > 0 {
                return None;
            }
            let v = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => return None,
            };
            vals[count] = v;
            count += 1;
        }

        if count == 4 {
            let n = (u32::from(vals[0]) << 18)
                | (u32::from(vals[1]) << 12)
                | (u32::from(vals[2]) << 6)
                | u32::from(vals[3]);
            buf.push(((n >> 16) & 0xff) as u8);
            if pad < 2 {
                buf.push(((n >> 8) & 0xff) as u8);
            }
            if pad == 0 {
                buf.push((n & 0xff) as u8);
            }
            count = 0;
            pad = 0;
        }
    }

    // Handle unpadded base64 tail (2 or 3 trailing chars).
    match count {
        0 => Some(buf),
        2 => {
            let n = (u32::from(vals[0]) << 18) | (u32::from(vals[1]) << 12);
            buf.push(((n >> 16) & 0xff) as u8);
            Some(buf)
        }
        3 => {
            let n =
                (u32::from(vals[0]) << 18) | (u32::from(vals[1]) << 12) | (u32::from(vals[2]) << 6);
            buf.push(((n >> 16) & 0xff) as u8);
            buf.push(((n >> 8) & 0xff) as u8);
            Some(buf)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    fn make_test_png(w: u32, h: u32) -> Vec<u8> {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(w, h, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
        });
        encode_png(&DynamicImage::ImageRgba8(img)).expect("encode test png")
    }

    #[test]
    fn detects_kitty_iterm2_and_multiplexer_terminals() {
        let env_from = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            move |k: &str| map.get(k).cloned()
        };
        assert_eq!(
            resolve_image_protocol_with_env(None, None, env_from(&[("KEEL_IMAGE_PROTOCOL", "kitty")])),
            ImageProtocol::Kitty { direct_only: false }
        );
        assert_eq!(
            resolve_image_protocol_with_env(None, None, env_from(&[("KEEL_IMAGE_PROTOCOL", "none"), ("TERM_PROGRAM", "ghostty")])),
            ImageProtocol::None
        );

        assert_eq!(
            resolve_image_protocol_with_env(None, None, env_from(&[("KITTY_WINDOW_ID", "1")])),
            ImageProtocol::Kitty { direct_only: false }
        );
        assert_eq!(
            resolve_image_protocol_with_env(None, None, env_from(&[("TERM_PROGRAM", "ghostty")])),
            ImageProtocol::Kitty { direct_only: false }
        );
        assert_eq!(
            resolve_image_protocol_with_env(None, None, env_from(&[("TERM_PROGRAM", "WezTerm")])),
            ImageProtocol::Kitty { direct_only: false }
        );
        assert_eq!(
            resolve_image_protocol_with_env(None, None, env_from(&[("KONSOLE_VERSION", "240200")])),
            ImageProtocol::Kitty { direct_only: true }
        );
        assert_eq!(
            resolve_image_protocol_with_env(None, None, env_from(&[("TERM_PROGRAM", "iTerm.app")])),
            ImageProtocol::ITerm2
        );
        // Multiplexer disables auto-detect, but explicit override wins.
        assert_eq!(
            resolve_image_protocol_with_env(
                None,
                None,
                env_from(&[("TMUX", "/tmp/tmux-1000/default"), ("KITTY_WINDOW_ID", "1")])
            ),
            ImageProtocol::None
        );
        assert_eq!(
            resolve_image_protocol_with_env(
                None,
                None,
                env_from(&[
                    ("TMUX", "/tmp/tmux-1000/default"),
                    ("PI_IMAGE_PROTOCOL", "kitty")
                ])
            ),
            ImageProtocol::Kitty { direct_only: false }
        );
        // Settings override env vars (matches Pi docs).
        assert_eq!(
            resolve_image_protocol_with_env(
                None,
                Some("none"),
                env_from(&[("PI_IMAGE_PROTOCOL", "kitty")])
            ),
            ImageProtocol::None
        );
        assert_eq!(
            resolve_image_protocol_with_env(
                Some("iterm2"),
                Some("kitty"),
                env_from(&[("KITTY_WINDOW_ID", "1")])
            ),
            ImageProtocol::ITerm2
        );
    }

    #[test]
    fn geometry_preserves_aspect_ratio_without_overflow() {
        let cell = CellMetrics {
            width_px: 10,
            height_px: 20,
        };
        // Wide 16:9 screenshot capped at 60 cols x 24 rows -> 600px wide x 337.5px tall -> 17 rows
        let (cols, rows) = compute_image_geometry(1920, 1080, cell, 60, 24);
        assert_eq!(cols, 60);
        assert_eq!(rows, 17);

        // Very tall 1:3 portrait image -> must tighten cols so rendered height <= 24 * 20 = 480px
        let (cols, rows) = compute_image_geometry(500, 1500, cell, 60, 24);
        assert!(rows <= 24);
        let rendered_px_h = f64::from(cols * cell.width_px) * (1500.0 / 500.0);
        assert!(rendered_px_h <= f64::from(rows * cell.height_px) + 0.5);

        // Small 60x40 icon -> should NOT upscale past native 6x2 cells
        let (cols, rows) = compute_image_geometry(60, 40, cell, 60, 24);
        assert_eq!(cols, 6);
        assert_eq!(rows, 2);
    }

    #[test]
    fn base64_roundtrip_and_whitespace() {
        let raw = b"hello kitty graphics protocol!";
        let b64 = encode_base64(raw);
        assert_eq!(decode_base64(&b64).as_deref(), Some(raw.as_slice()));
        assert_eq!(
            decode_base64(&format!("  {b64}\n")).as_deref(),
            Some(raw.as_slice())
        );
    }

    #[test]
    fn extracts_quoted_bare_and_markdown_image_paths() {
        let dir = std::env::temp_dir().join(format!("hux-img-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("screenshot-2026-11-30.png");
        let spaced = dir.join("my screenshot.png");
        let png = make_test_png(32, 24);
        std::fs::write(&shot, &png).unwrap();
        std::fs::write(&spaced, &png).unwrap();

        let prompt = format!(
            "{} whats going on here? Also check '{}' and @screenshot-2026-11-30.png",
            shot.display(),
            spaced.display()
        );
        let found = extract_image_paths_from_text(&prompt, &dir);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], shot);
        assert_eq!(found[1], spaced);

        let md_line = format!("Here is the capture: ![screen]({})", shot.display());
        let md_found = extract_markdown_image_paths(&md_line, &dir);
        assert_eq!(md_found, vec![shot.clone()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kitty_presenter_uploads_once_and_reuses_placement() {
        let png = make_test_png(120, 80);
        let att = ImageAttachment {
            data: encode_base64(&png),
            mime_type: "image/png".to_owned(),
            path: Some("shot.png".to_owned()),
        };

        let mut cache = ImageCache::default();
        let img = cache.load_attachment(&att).expect("load attachment");
        assert_eq!((img.orig_width, img.orig_height), (120, 80));

        let mut presenter = ImagePresenter::new(ImageProtocol::Kitty { direct_only: false });
        let p1 = ImagePlacement {
            cache_key: img.cache_key.clone(),
            screen_rect: Rect::new(1, 2, 12, 4),
            total_rows: 4,
            crop_top_rows: 0,
            crop_bottom_rows: 0,
            cols: 12,
        };

        // First frame transmits (`a=t`) and places (`a=p`).
        let mut out1 = Vec::new();
        presenter
            .sync_placements(&mut out1, std::slice::from_ref(&p1), &mut cache)
            .unwrap();
        let s1 = String::from_utf8(out1).unwrap();
        assert!(s1.contains("a=t,f=100,i=1,q=2"));
        assert!(s1.contains("a=p,i=1,p=1,c=12,C=1,q=2"));

        // Identical second frame writes nothing (zero flicker).
        let mut out2 = Vec::new();
        presenter
            .sync_placements(&mut out2, std::slice::from_ref(&p1), &mut cache)
            .unwrap();
        assert_eq!(out2, [] as [u8; 0]);

        // Scrolled frame reuses `i=1` with `a=p` (no re-transmit!).
        let p2 = ImagePlacement {
            screen_rect: Rect::new(1, 5, 12, 4),
            ..p1.clone()
        };
        let mut out3 = Vec::new();
        presenter
            .sync_placements(&mut out3, std::slice::from_ref(&p2), &mut cache)
            .unwrap();
        let s3 = String::from_utf8(out3).unwrap();
        assert!(!s3.contains("a=t"));
        assert!(s3.contains("a=d,d=a,q=2"));
        assert!(s3.contains("\x1b[6;2H\x1b_Ga=p,i=1,p=1,c=12,C=1,q=2\x1b\\"));

        // Partially scrolled (cropped) frame transmits cropped PNG with `a=T` + temp ID.
        let p3 = ImagePlacement {
            screen_rect: Rect::new(1, 0, 12, 2),
            total_rows: 4,
            crop_top_rows: 2,
            crop_bottom_rows: 0,
            ..p1
        };
        let mut out4 = Vec::new();
        presenter
            .sync_placements(&mut out4, std::slice::from_ref(&p3), &mut cache)
            .unwrap();
        let s4 = String::from_utf8(out4).unwrap();
        assert!(s4.contains("a=T,f=100,i=1000001,c=12,C=1,q=2"));

        // A fullscreen resize cleared the terminal's image store. Never try
        // to place the cached ID without uploading the bytes again.
        let mut resized = Vec::new();
        presenter.clear_all(&mut resized).unwrap();
        presenter.sync_placements(&mut resized, &[p2], &mut cache).unwrap();
        assert!(String::from_utf8(resized).unwrap().contains("a=t,f=100"));
    }

    #[test]
    fn iterm2_presenter_includes_size_and_dimensions() {
        let png = make_test_png(80, 40);
        let att = ImageAttachment {
            data: encode_base64(&png),
            mime_type: "image/png".to_owned(),
            path: None,
        };
        let mut cache = ImageCache::default();
        let img = cache.load_attachment(&att).expect("load attachment");

        let mut presenter = ImagePresenter::new(ImageProtocol::ITerm2);
        let p = ImagePlacement {
            cache_key: img.cache_key.clone(),
            screen_rect: Rect::new(1, 3, 10, 3),
            total_rows: 3,
            crop_top_rows: 0,
            crop_bottom_rows: 0,
            cols: 10,
        };
        let mut out = Vec::new();
        presenter
            .sync_placements(&mut out, std::slice::from_ref(&p), &mut cache)
            .unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("\x1b[4;2H\x1b]1337;File=inline=1;size="));
        assert!(s.contains(";width=10;height=3;preserveAspectRatio=1:"));
        assert!(s.contains('\x07'));
    }
}
