//! Decode coordinator — bridges NavigationService, WicLoader, and Direct2DViewer
//!
//! Pipeline:
//! 1. User requests current image
//! 2. Spawn WIC decode on blocking pool (returns DecodedPixels, thread-safe)
//! 3. On main thread: poll result + upload egui texture
//! 4. Apply to viewer via set_image_gpu
//!
//! Rapid navigation: a small LRU pre-decode cache (capped) holds decoded
//! images so a fast hold hits the cache and shows instantly instead of
//! waiting on WIC each step. Adjacent images (±2) are pre-decoded in the
//! background so a pause between navigations warms the cache. While a
//! decode is in flight, further navigation steps are queued and replayed
//! one-by-one after the current decode lands (cover-style: overwrite to the
//! newest so a held key "follows the hand" without replaying a backlog).

use std::path::PathBuf;
use std::time::SystemTime;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use std::collections::VecDeque;
use aperture_core::{NavigationService, ImageLoadResult};
use crate::{Direct2DViewer, SlideDir, decode_file, DecodedPixels, DecodedGpuImage};

type DecodeId = u64;

/// Quality tier of a cached decode. The immediate neighbours (±1) are decoded
/// at full display size; the further neighbours (±2) at a low clamp so
/// warm-up is cheap and a flick-past still shows something instantly. A
/// low-tier hit can be upgraded to full asynchronously (progressive display).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Full,
    Low,
}

/// Clamp dimension for the low (preview) tier. Large enough that a
/// flick-past / walk image looks crisp as a soft on-screen frame, but small
/// enough that decoding it is near-instant (a 640px decode is ~O(1/12) the
/// pixels of a 2×4K full decode). Full-size decodes still happen in the
/// background to upgrade the displayed image.
const LOW_RES_DIM: u32 = 640;

/// Resolution ceiling for the full (display) tier. A folder of 8K/5K wallpapers
/// would otherwise trigger near-full-resolution WIC decodes (up to `max_dim` =
/// 7680), which is expensive per image and — for several concurrent decodes —
/// enough to stall the machine. Capping the full tier at 4096 keeps the
/// displayed image crisp on the vast majority of displays while bounding the
/// decode cost. In practice this is additionally clamped to the device's
/// `max_texture_dimension_2d` (often 2048/4096) so the uploaded texture never
/// exceeds what the GPU can hold.
const FULL_RES_DIM: u32 = 4096;

/// Compute the full-tier decode clamp: at least 1080 (never decode so small a
/// full image looks soft on a large display), at most `min(FULL_RES_DIM, limit)`.
/// `limit` is the device's `max_texture_dimension_2d`; the clamp never exceeds
/// it because egui's `load_texture` asserts on an oversized texture.
///
/// The lower bound is itself capped by `limit` before clamping: `u32::clamp`
/// PANICS when `min > max`, which would happen on a device reporting a
/// `max_texture_dimension_2d` below 1080. In that (rare) case we simply decode
/// at the device limit instead of crashing.
fn full_clamp(viewport_max: u32, limit: u32) -> u32 {
    let hi = FULL_RES_DIM.min(limit).max(1);
    let lo = 1080.min(hi);
    (viewport_max.saturating_mul(2)).clamp(lo, hi)
}

/// Hard cap on background (prefetch + upgrade) decodes running at once,
/// counted PER TIER.
///
/// `predecode_adjacent` runs every frame and re-targets the ±2 window around
/// the current index. When the user pages fast (PageUp/PageDown), that window
/// moves wholesale on every step, so the previous window's jobs are still
/// decoding while new ones are spawned. Dropping a job's receiver does NOT
/// abort its `spawn_blocking` task — the WIC decode keeps running and keeps
/// its pixel buffer alive — so pruning alone cannot bound memory. These
/// counters gate *spawning*: at the cap, `predecode_adjacent` skips the new
/// targets and retries on the next frame (it runs every frame anyway).
///
/// Separate budgets because the tiers cost wildly different amounts: a full
/// decode is up to 4096×4096×4 = 64 MiB, a low one 640×640×4 = 1.6 MiB. One
/// shared cap of 4 would either starve the cheap tier or allow 4 concurrent
/// 64 MiB buffers; 2 full + 4 low bounds the in-flight pixels at ~134 MiB.
const MAX_INFLIGHT_FULL_DECODES: usize = 2;
const MAX_INFLIGHT_LOW_DECODES: usize = 4;

/// Maximum background prefetch results uploaded to GPU textures per frame.
/// A full-tier upload is a 4096×4096 texture; draining a whole burst in one
/// frame is what turns "paging fast" into a visible stall. Jobs left in the
/// queue keep their result in the channel and are picked up next frame.
const MAX_PREFETCH_UPLOADS_PER_FRAME: usize = 2;

/// Ceiling on a single WIC decode. The main request slot is single and has no
/// other escape hatch, so one hung decode (dropped network share, corrupt
/// file) would freeze navigation until the app is restarted. On timeout the
/// task reports a failure and the slot frees up.
const DECODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Pre-decode cache for decoded images (LRU, capped). Adjacent images
/// are decoded ahead so a fast navigation shows the target instantly
/// instead of blocking on WIC (the "predecode adjacent + hit-display"
/// idea, adapted to egui: we cache the fully-uploaded `DecodedGpuImage`).
pub struct PredecodeCache {
    entries: Mutex<VecDeque<(PathBuf, SystemTime, Arc<DecodedGpuImage>, Tier)>>,
    cap: usize,
}

impl PredecodeCache {
    pub fn new(cap: usize) -> Self {
        Self { entries: Mutex::new(VecDeque::new()), cap: cap.max(1) }
    }

    /// Fetch a cached image by `path` if its file `modified` stamp matches (so
    /// a file edited on disk invalidates the entry), and only if it is at
    /// least the requested tier. A `Low` hit is never returned when `Full`
    /// was requested — the caller then knows to start a full-size decode.
    ///
    /// The entry is KEPT (and moved to the front): paging away and back must
    /// stay an instant hit. Removing it meant every round trip re-decoded the
    /// same image, which is what made back-and-forth paging thrash the decoder.
    pub fn take(&self, path: &PathBuf, modified: SystemTime, min_tier: Tier)
        -> Option<Arc<DecodedGpuImage>>
    {
        let mut e = self.entries.lock();
        let pos = e.iter().position(|(p, m, _, t)| p == path && *m == modified && tier_at_least(*t, min_tier))?;
        let entry = e.remove(pos).unwrap();
        let img = entry.2.clone();
        e.push_front(entry);
        Some(img)
    }

    /// Insert an image keyed by `(path, modified)`, evicting the LRU tail if
    /// over capacity. One logical entry per `(path, modified)`: a full insert
    /// replaces/upgrades any existing low entry; a low insert is ignored if a
    /// full entry is already present (it would be a wasteful downgrade below
    /// what's already available). The entry is moved to the front (LRU).
    pub fn insert(&self, path: PathBuf, modified: SystemTime, img: Arc<DecodedGpuImage>, tier: Tier) {
        let mut e = self.entries.lock();
        // Is there already a Full entry? (it satisfies any tier requirement)
        if let Some(pos) = e.iter().position(|(p, m, _, t)| p == &path && *m == modified && *t == Tier::Full) {
            if tier == Tier::Full {
                // Replace pixels and refresh LRU position.
                let mut entry = e.remove(pos).unwrap();
                entry.2 = img;
                e.push_front(entry);
            } else {
                // Full already present; a Low insert is redundant.
                let entry = e.remove(pos).unwrap();
                e.push_front(entry);
            }
            return;
        }
        // No Full entry. Replace any existing Low entry (either tier insert
        // updates it — a Full insert here is an upgrade to Low→Full).
        if let Some(pos) = e.iter().position(|(p, m, _, _)| p == &path && *m == modified) {
            e.remove(pos);
        }
        e.push_front((path, modified, img, tier));
        while e.len() > self.cap {
            e.pop_back();
        }
    }

    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    /// True if an entry for `path` with a matching `modified` stamp exists at
    /// (or above) the requested tier.
    pub fn contains(&self, path: &PathBuf, modified: SystemTime, min_tier: Tier) -> bool {
        let e = self.entries.lock();
        e.iter().any(|(p, m, _, t)| p == path && *m == modified && tier_at_least(*t, min_tier))
    }
}

/// Whether `have` satisfies the requirement `want` (Full ≥ Low).
fn tier_at_least(have: Tier, want: Tier) -> bool {
    match (have, want) {
        (Tier::Full, Tier::Low) | (Tier::Full, Tier::Full) | (Tier::Low, Tier::Low) => true,
        (Tier::Low, Tier::Full) => false,
    }
}

pub struct DecodeCoordinator {
    nav: Arc<Mutex<NavigationService>>,
    viewer: Arc<Mutex<Direct2DViewer>>,
    /// egui context for uploading decoded frames as egui textures.
    /// `poll()` runs on the main thread, where `load_texture` is safe.
    ctx: egui::Context,
    /// The GPU's 2D texture dimension limit (from device limits). Decoded
    /// textures must never exceed this on either axis, or egui's `load_texture`
    /// debug-asserts (and wgpu rejects) the upload. Guards the full-tier clamp.
    max_texture_dim: u32,
    next_id: Mutex<DecodeId>,
    pending: Mutex<Option<oneshot::Receiver<DecodeResponse>>>,
    /// Navigation steps waiting to be replayed after the in-flight decode.
    queued_steps: Mutex<VecDeque<SlideDir>>,
    /// Background pre-decode jobs (adjacent-image warm-up). Each carries its
    /// own oneshot receiver; `poll` drains them and caches the uploaded
    /// GPU image in `precache`. These never touch the viewer — they only
    /// warm the cache so the next `request_current` is an instant hit.
    prefetch: Mutex<Vec<PrefetchJob>>,
    /// Decoded-GPU-image LRU cache for instant navigation hits.
    pub precache: PredecodeCache,
    /// Path of the image currently displayed in the viewer. Used so a
    /// background full-size upgrade can detect "this low frame is still the
    /// current image" and sharpen it in place when the full decode lands.
    displayed_path: Mutex<PathBuf>,
    /// Set when a decode was spawned as a LOW preview for a path that still
    /// needs a FULL upgrade. `poll` consumes it after the low decode lands to
    /// kick the full-size decode.
    pending_upgrade_path: Mutex<Option<PathBuf>>,
    /// Paths in the current ±2 pre-decode window. `predecode_adjacent` writes
    /// it; `drain_prefetch` uses it to discard results for images the user has
    /// already paged past — without it, every stale decode in a burst gets a
    /// full-size GPU upload that is thrown away one frame later.
    wanted: Mutex<Vec<PathBuf>>,
    /// Message from the most recent failed decode, drained by the app so it
    /// can surface a toast. Without this the failure only reached the log and
    /// the viewer silently kept showing the previous image.
    last_error: Mutex<Option<String>>,
    /// Live count of background decode tasks (prefetch + upgrade), per tier.
    /// Bumped in `spawn_decode`, decremented by an RAII guard inside the
    /// spawned task so a panic or early return can't leak a slot. See
    /// `MAX_INFLIGHT_FULL_DECODES` / `MAX_INFLIGHT_LOW_DECODES`.
    inflight_full: Arc<AtomicUsize>,
    inflight_low: Arc<AtomicUsize>,
}

/// Decrements the in-flight background-decode counter when the spawned decode
/// task finishes (or unwinds), so the cap can't be leaked.
struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A background pre-decode job. `rx` receives the decode result; `path` +
/// `modified` key the cache entry on completion. `tier` records which clamp
/// the decode used (`Full` or `Low`). `upgrade` marks a job whose full-size
/// result should ALSO replace a currently-displayed low-tier image
/// (progressive sharpen), not just warm the cache.
struct PrefetchJob {
    path: PathBuf,
    modified: SystemTime,
    rx: oneshot::Receiver<DecodeResponse>,
    tier: Tier,
    upgrade: bool,
}

pub struct DecodeResponse {
    pub id: DecodeId,
    pub path: PathBuf,
    pub result: ImageLoadResult,
    pub direction: SlideDir,
    pub pixels: Option<DecodedPixels>,
    /// egui texture view populated by `poll()` once the decode lands.
    pub gpu_image: Option<Arc<DecodedGpuImage>>,
}

impl DecodeCoordinator {
    pub fn new(
        nav: Arc<Mutex<NavigationService>>,
        viewer: Arc<Mutex<Direct2DViewer>>,
        ctx: egui::Context,
        max_texture_dim: u32,
    ) -> Self {
        Self {
            nav,
            viewer,
            ctx,
            max_texture_dim: max_texture_dim.max(1),
            next_id: Mutex::new(0),
            pending: Mutex::new(None),
            queued_steps: Mutex::new(VecDeque::new()),
            prefetch: Mutex::new(Vec::new()),
            precache: PredecodeCache::new(5),
            displayed_path: Mutex::new(PathBuf::new()),
            pending_upgrade_path: Mutex::new(None),
            wanted: Mutex::new(Vec::new()),
            last_error: Mutex::new(None),
            inflight_full: Arc::new(AtomicUsize::new(0)),
            inflight_low: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Whether another background decode of `tier` may be spawned.
    fn has_decode_slot(&self, tier: Tier) -> bool {
        match tier {
            Tier::Full => self.inflight_full.load(Ordering::Relaxed) < MAX_INFLIGHT_FULL_DECODES,
            Tier::Low => self.inflight_low.load(Ordering::Relaxed) < MAX_INFLIGHT_LOW_DECODES,
        }
    }

    pub fn request_current(&self, direction: SlideDir) -> DecodeId {
        // Cover-style navigation: if a decode is already in flight, the
        // user is likely holding an arrow key and paging FAST. We don't
        // want to replay a backlog (that lags behind and keeps flipping
        // after the key is released) — we OVERWRITE any queued step with
        // the newest direction so the next decode jumps straight to the
        // latest requested image ("follow the hand"). This makes hold-to-
        // page feel immediate and stop exactly on release.
        {
            let mut pending = self.pending.lock();
            if pending.is_some() {
                let mut q = self.queued_steps.lock();
                q.clear();
                q.push_back(direction);
                return 0;
            }
            // Reserve the slot so chained requests see "busy".
            // We insert a placeholder None replaced below.
            *pending = None;
        }

        let nav_guard = self.nav.lock();
        let item = match nav_guard.current() {
            Some(it) => it,
            None => {
                tracing::debug!("request_current: no current item");
                return 0;
            }
        };
        let path = item.path.clone();
        let modified = item.modified;
        // Release the nav lock before taking a cache hit / spawning decode.
        drop(nav_guard);

        // Already on screen (e.g. a queued step replayed after the index came
        // back round): don't re-decode and don't slide the image onto itself.
        if *self.displayed_path.lock() == path {
            self.request_full_upgrade(path, modified);
            return 0;
        }

        // Full-quality cache hit → display instantly (no WIC wait). Keyed on
        // file mtime so a file edited on disk invalidates the stale entry.
        if let Some(cached) = self.precache.take(&path, modified, Tier::Full) {
            tracing::info!("full precache hit, applying {} instantly", path.display());
            *self.displayed_path.lock() = path.clone();
            self.viewer.lock().set_image_gpu(cached, direction);
            return 0;
        }
        // Low-quality cache hit → show it immediately (direct cut, no slide)
        // and kick a background full-size decode to progressively sharpen it.
        if let Some(cached) = self.precache.take(&path, modified, Tier::Low) {
            tracing::info!("low precache hit, applying {} instantly (upgrading)", path.display());
            // Display the low tier now, sharpening to full when the async
            // upgrade lands. No slide on a low hit (it may be a flick-past).
            *self.displayed_path.lock() = path.clone();
            let low = cached;
            self.viewer.lock().set_image_gpu(low, SlideDir::None);
            self.request_full_upgrade(path, modified);
            return 0;
        }
        // No cache entry at all. Decode the LOW tier first (cheap, so the
        // image appears without a blank frame), then request the full-size
        // upgrade. This is the always-forward "never show a blank" path.
        tracing::debug!("request_current: decoding (low) {}", path.display());
        *self.displayed_path.lock() = path.clone();
        *self.pending_upgrade_path.lock() = Some(path.clone());
        let mut next = self.next_id.lock();
        *next += 1;
        let id = *next;
        drop(next);
        let rx = self.spawn_decode(path.clone(), LOW_RES_DIM, LOW_RES_DIM, SlideDir::None, id, Tier::Low);
        *self.pending.lock() = Some(rx);
        id
    }

    /// A low-tier image is now displayed (or about to be); decode the
    /// full-size version in the background and apply it when ready
    /// (progressive sharpen). The upgrade runs as a background prefetch job
    /// that warms `precache` (Full) and, if the full decode lands while this
    /// path is still the displayed image, `drain_prefetch` applies it to the
    /// viewer as well — sharpening the low frame in place with a direct cut.
    ///
    /// Returns `false` when no full decode could be started (all slots busy),
    /// so the caller can retry on a later frame instead of silently leaving
    /// the image stuck at 640 px.
    fn request_full_upgrade(&self, path: PathBuf, modified: SystemTime) -> bool {
        tracing::debug!("request_current: upgrading {} to full", path.display());
        let viewport = self.viewer.lock().viewport_size();
        let tw = full_clamp(viewport.0.max(viewport.1), self.max_texture_dim);
        let th = full_clamp(viewport.0.max(viewport.1), self.max_texture_dim);
        let mut jobs = self.prefetch.lock();
        let existing = jobs.iter().any(|j| j.path == path && j.tier == Tier::Full);
        if !existing {
            // Respect the in-flight cap: at the limit the upgrade waits for a
            // slot instead of stacking another 64 MB decode on a burst.
            if !self.has_decode_slot(Tier::Full) {
                return false;
            }
            let rx = self.spawn_decode(path.clone(), tw, th, SlideDir::None, 0, Tier::Full);
            jobs.push(PrefetchJob { path, modified, rx, tier: Tier::Full, upgrade: true });
            true
        } else {
            // A full decode for this path is already in flight; mark it so it
            // sharpens the viewer if the image is still on screen.
            if let Some(j) = jobs.iter_mut().find(|j| j.path == path && j.tier == Tier::Full) {
                j.upgrade = true;
            }
            true
        }
    }

    /// Spawn a WIC decode for `path` at the given target clamp and return
    /// its oneshot receiver. The decode runs on `spawn_blocking`; the
    /// receiver is drained by `poll` (main request) or by the prefetch
    /// path. `direction` is echoed back so `poll` knows which image the
    /// request belongs to. `id` is the monotonic decode id for the main
    /// request (0 for background prefetches).
    fn spawn_decode(
        &self,
        path: PathBuf,
        tw: u32,
        th: u32,
        direction: SlideDir,
        id: u64,
        tier: Tier,
    ) -> oneshot::Receiver<DecodeResponse> {
        let (tx, rx) = oneshot::channel();

        let path_for_error = path.clone();
        let path_for_send = path.clone();
        let counter = match tier {
            Tier::Full => self.inflight_full.clone(),
            Tier::Low => self.inflight_low.clone(),
        };
        counter.fetch_add(1, Ordering::Relaxed);

        tokio::spawn(async move {
            // Releases the in-flight slot however this task ends.
            let _guard = InflightGuard(counter);
            // A hung WIC decode (dropped network share, corrupt file) would
            // otherwise hold the single main-request slot forever and freeze
            // navigation until restart.
            let result = match tokio::time::timeout(
                DECODE_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    decode_file(&path, tw, th)
                }),
            )
            .await
            {
                Ok(joined) => joined.unwrap_or_else(|e| Err(anyhow::anyhow!("Join error: {}", e))),
                Err(_) => Err(anyhow::anyhow!(
                    "decode timed out after {}s",
                    DECODE_TIMEOUT.as_secs()
                )),
            };

            match result {
                Ok(pixels) => {
                    tracing::debug!("decode OK: {}x{} for {}", pixels.width, pixels.height, path_for_send.display());
                    let res = ImageLoadResult {
                        path: path_for_send.to_string_lossy().to_string(),
                        width: pixels.width,
                        height: pixels.height,
                        source_width: pixels.source_width,
                        source_height: pixels.source_height,
                        is_success: true,
                        error_message: None,
                    };
                    let _ = tx.send(DecodeResponse {
                        id,
                        path: path_for_send,
                        result: res,
                        direction,
                        pixels: Some(pixels),
                        gpu_image: None, // populated on the main thread in poll()
                    });
                }
                Err(e) => {
                    tracing::warn!("decode failed for {}: {}", path_for_error.display(), e);
                    let res = ImageLoadResult::failed(
                        path_for_error.to_string_lossy().to_string(),
                        format!("{}", e),
                    );
                    let _ = tx.send(DecodeResponse {
                        id,
                        path: path_for_error,
                        result: res,
                        direction,
                        pixels: None,
                        gpu_image: None,
                    });
                }
            }
        });

        rx
    }

    /// Warm the pre-decode cache with the images adjacent (±2) to the
    /// current nav index, so a fast hold hits the cache instead of waiting
    /// on WIC. Never touches the viewer — it only fills `precache`. Call
    /// after a navigation lands.
    pub fn predecode_adjacent(&self) {
        // Build the ±2 window WITHOUT cloning the whole item list: this runs
        // every frame, and `items().to_vec()` on a 10k-image folder cloned
        // 10k PathBufs per frame just to read four of them.
        let (targets, full_dim) = {
            let nav_guard = self.nav.lock();
            let count = nav_guard.count();
            // No images (e.g. a folder with nothing decodable) → nothing to
            // pre-decode, and the modulo below would panic on `% 0`.
            if count == 0 {
                return;
            }
            let idx = nav_guard.current_index();
            let items = nav_guard.items();
            let viewport = { self.viewer.lock().viewport_size() };
            let full_dim = full_clamp(viewport.0.max(viewport.1), self.max_texture_dim);

            // Candidate window: ±2 around the current index. The immediate
            // neighbours (±1) are decoded FULL so a single tapped next is a full
            // instant hit (and can slide); the far neighbours (±2) are decoded
            // LOW so warm-up is near-free and a quick flick-past shows something
            // instead of a blank frame (then upgrades to full in the background).
            let mut targets: Vec<(PathBuf, SystemTime, Tier)> = Vec::with_capacity(4);
            let push = |i: usize, tier: Tier, out: &mut Vec<(PathBuf, SystemTime, Tier)>| {
                // `back`/`fwd` can land on the current index when the folder
                // has 1-2 images — skip those, they'd decode what's on screen.
                if i == idx { return; }
                if let Some(it) = items.get(i) {
                    out.push((it.path.clone(), it.modified, tier));
                }
            };
            for d in 1..=2 {
                // `count` is > 0 here (guarded above). Use `d % count` so the
                // subtraction `idx + count - (d % count)` can't underflow a
                // usize when count < d (e.g. count=1, d=2): `% count` gives 0,
                // so `idx + count - 0 = count`, then `% count = 0` — safe.
                let tier = if d == 1 { Tier::Full } else { Tier::Low };
                push((idx + count - d % count) % count, tier, &mut targets);
                push((idx + d) % count, tier, &mut targets);
            }
            (targets, full_dim)
        };

        // Publish the window so `drain_prefetch` can drop results for images
        // the user has already paged past.
        let wanted: Vec<PathBuf> = targets.iter().map(|(p, _, _)| p.clone()).collect();
        let displayed = self.displayed_path.lock().clone();
        *self.wanted.lock() = wanted.clone();

        let mut jobs = self.prefetch.lock();
        // Drop in-flight jobs that fell out of the window. Their decodes keep
        // running (dropping the receiver doesn't abort `spawn_blocking`), but
        // nobody will upload or cache the result. Without this, a fast page
        // sequence leaves one job per passed image in the vector.
        //
        // The displayed path is always kept: `request_current` may be waiting
        // on an in-flight full decode for it, and dropping that job would make
        // the same image decode twice.
        jobs.retain(|j| j.path == displayed || wanted.iter().any(|p| *p == j.path));
        // Warm the window until the in-flight cap is reached.
        for (path, modified, tier) in targets {
            if self.precache.contains(&path, modified, tier) {
                continue;
            }
            if jobs.iter().any(|j| j.path == path) {
                continue;
            }
            if !self.has_decode_slot(tier) {
                // At the cap — try again next frame (this runs every frame).
                break;
            }
            let (td, clim) = match tier {
                Tier::Full => (full_dim, full_dim),
                Tier::Low => (LOW_RES_DIM, LOW_RES_DIM),
            };
            let rx = self.spawn_decode(path.clone(), td, clim, SlideDir::None, 0, tier);
            jobs.push(PrefetchJob { path, modified, rx, tier, upgrade: false });
        }
    }

    pub fn poll(&self) -> Option<DecodeId> {
        // Drain completed background prefetches FIRST so a full-size upgrade
        // that finished since last frame is applied even on frames where no
        // main decode lands (the `pending` slot is empty).
        self.drain_prefetch();

        let mut pending = self.pending.lock();
        let rx = match pending.as_mut() {
            Some(rx) => rx,
            None => return None,
        };
        // `None` = the slot freed without a result (decode task cancelled /
        // runtime shutting down). It must still fall through to the queue
        // replay below, otherwise `queued_steps` is never drained and the nav
        // index stays permanently ahead of what's on screen.
        let resp = match rx.try_recv() {
            Ok(r) => Some(r),
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => {
                *pending = None;
                None
            }
        };

        *pending = None;
        drop(pending);

        let mut landed_id = None;
        if let Some(resp) = resp {
            let current = *self.next_id.lock();
            if resp.id != current {
                tracing::debug!("Discarding stale decode {} (current={})", resp.id, current);
            } else if !resp.result.is_success {
                tracing::warn!("Decode failed for {}: {:?}", resp.path.display(), resp.result.error_message);
                let name = resp
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| resp.path.to_string_lossy().into_owned());
                *self.last_error.lock() = Some(format!("Could not open {name}"));
            } else if let Some(pixels) = resp.pixels {
                // Upload to an egui texture on the main thread and hand it to
                // the viewer, which stores it in `current_gpu` so the egui
                // painter can render it next frame.
                if let Some(gpu_image) = self.upload_pixels(pixels) {
                    *self.displayed_path.lock() = resp.path.clone();
                    self.viewer.lock().set_image_gpu(gpu_image, resp.direction);
                }
                landed_id = Some(resp.id);
            }
        }

        // If the just-landed decode was a LOW preview that still needs a
        // FULL upgrade, kick the full-size decode now (it runs as a
        // prefetch, warming the cache and sharpening the displayed image).
        // The path is only cleared once the upgrade actually started, so a
        // slot-starved burst retries on the next frame instead of leaving the
        // image stuck at 640 px forever.
        let pending_up = self.pending_upgrade_path.lock().clone();
        if let Some(p) = pending_up {
            if *self.displayed_path.lock() == p {
                let modified = self.nav.lock().current().map(|it| it.modified).unwrap_or_else(|| {
                    // Fall back to a 0-mod stamp; only used for cache keying.
                    std::time::SystemTime::UNIX_EPOCH
                });
                if self.request_full_upgrade(p, modified) {
                    *self.pending_upgrade_path.lock() = None;
                }
            } else {
                // The user moved on; nothing to sharpen.
                *self.pending_upgrade_path.lock() = None;
            }
        }

        // Replay the next queued navigation step. The queue is cover-style
        // (overwritten to the newest direction), so at most one step is ever
        // waiting and the target is always the latest index — a direct cut is
        // the right presentation for it.
        let next_step = self.queued_steps.lock().pop_front();
        if let Some(dir) = next_step {
            self.request_current(dir);
        }

        landed_id
    }

    /// Upload `pixels` to an egui texture (main thread). Takes ownership so
    /// the 64 MiB pixel buffer is moved into the upload instead of cloned.
    /// Returns the image, or `None` if the upload failed.
    fn upload_pixels(&self, pixels: DecodedPixels) -> Option<Arc<DecodedGpuImage>> {
        let (path, width, height) = (pixels.path.clone(), pixels.width, pixels.height);
        match DecodedGpuImage::from_pixels(&self.ctx, pixels) {
            Ok(gpu_image) => {
                tracing::info!("Uploaded egui texture for {} ({}x{})", path, width, height);
                Some(Arc::new(gpu_image))
            }
            Err(e) => {
                tracing::error!("Failed to upload egui texture for {}: {}", path, e);
                None
            }
        }
    }

    /// Drain completed background prefetch decodes and cache the GPU
    /// images. Failed/incomplete prefetches are dropped silently.
    fn drain_prefetch(&self) {
        // Snapshot both filters BEFORE taking the jobs lock so the two locks
        // are never held at once (parking_lot is not reentrant, and lock order
        // must stay consistent with `predecode_adjacent`).
        let wanted: Vec<PathBuf> = self.wanted.lock().clone();
        let displayed = self.displayed_path.lock().clone();
        let mut jobs = self.prefetch.lock();
        let mut uploads = 0usize;
        let mut i = 0;
        while i < jobs.len() {
            // Budget check BEFORE `try_recv`: once a result is pulled out of
            // the channel it can't be put back, and dropping it means the
            // next `predecode_adjacent` sees a cold cache and decodes the
            // same image again. Leaving it in the channel lets the next frame
            // upload it.
            if uploads >= MAX_PREFETCH_UPLOADS_PER_FRAME {
                break;
            }
            let done = match jobs[i].rx.try_recv() {
                Ok(r) => Some(r),
                Err(oneshot::error::TryRecvError::Empty) => {
                    i += 1;
                    None
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    jobs.swap_remove(i);
                    None
                }
            };
            let Some(resp) = done else { continue };
            let job = jobs.swap_remove(i);
            // Skip results the user has already paged past: uploading a
            // 4096×4096 texture that is dropped one frame later is exactly the
            // stall that makes fast paging feel like a hang. An `upgrade` job
            // for the image still on screen is always honoured.
            let live_upgrade = job.upgrade && job.tier == Tier::Full && job.path == displayed;
            let still_wanted = wanted.iter().any(|p| *p == job.path);
            if !(live_upgrade || still_wanted) {
                continue;
            }
            if resp.result.is_success {
                if let Some(pixels) = resp.pixels {
                    if let Some(gpu_image) = self.upload_pixels(pixels) {
                        uploads += 1;
                        self.precache.insert(job.path.clone(), job.modified, gpu_image.clone(), job.tier);
                        // This was a full-size upgrade for an image still
                        // displayed as low → sharpen it in place (direct cut).
                        if live_upgrade {
                            self.viewer.lock().set_image_gpu(gpu_image, SlideDir::None);
                        }
                    }
                }
            }
            // Stay at index `i` after swap_remove — the next job shifted in.
        }
    }

    /// Clear the pre-decode cache and cancel any in-flight prefetches.
    /// Called on folder navigation so stale entries don't leak across
    /// folders.
    pub fn clear_caches(&self) {
        self.precache.clear();
        // Dropping the receivers makes the tokio send a no-op (Closed),
        // which drain_prefetch will later prune. The in-flight counters are
        // deliberately NOT reset: the dropped tasks are still decoding and
        // will decrement them themselves when they finish.
        self.prefetch.lock().clear();
        self.wanted.lock().clear();
        // Also drop the main request: a decode for the PREVIOUS folder that
        // lands after the switch would otherwise be applied to the viewer for
        // one frame, showing an image from the folder the user just left.
        *self.pending.lock() = None;
        *self.pending_upgrade_path.lock() = None;
        self.queued_steps.lock().clear();
    }

    /// True while navigation steps are still waiting to be displayed.
    pub fn has_queued(&self) -> bool {
        !self.queued_steps.lock().is_empty()
    }

    /// True while a decode is in flight OR a navigation step is queued.
    /// Used by the "ready-confirm" arrow-key hold to wait until the
    /// previous image has fully decoded+displayed before advancing.
    pub fn is_busy(&self) -> bool {
        self.pending.lock().is_some() || self.has_queued()
    }

    pub fn current_id(&self) -> DecodeId {
        *self.next_id.lock()
    }

    /// Path of the image actually on screen.
    ///
    /// `NavigationService::current()` is the TARGET; while a decode is in
    /// flight (or after one failed) the viewer still shows the previous image.
    /// The status bar reads this so the filename always describes what the
    /// user is looking at instead of naming a file that failed to load.
    pub fn displayed_path(&self) -> PathBuf {
        self.displayed_path.lock().clone()
    }

    /// Take the pending decode-failure message, if any.
    pub fn take_error(&self) -> Option<String> {
        self.last_error.lock().take()
    }
}

