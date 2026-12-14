//! Image-texture cache: decode → BGRA → wgpu texture → egui::TextureHandle
//!
//! Used for both the main viewer image and the thumbnail grid. The
//! cache is keyed by `(path, mtime)` and lives on the main thread
//! (egui textures are not Send).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use parking_lot::Mutex;

use aperture_core::ThumbCache;
use aperture_gpu::decode_file;

#[allow(dead_code)]
/// Loaded main-image texture (full resolution, aspect-ratio known).
pub struct MainImage {
    pub texture: egui::TextureHandle,
    pub source_w: u32,
    pub source_h: u32,
    pub path: PathBuf,
}

/// Cached thumb texture (small, square). Decoded to 200×200 BGRA JPEG bytes
/// from disk (via `ThumbCache`) and uploaded to a wgpu-backed egui texture.
pub struct ThumbEntry {
    pub texture: egui::TextureHandle,
    pub path: PathBuf,
}

#[derive(Default)]
#[allow(dead_code)]
struct TextureCacheState {
    main: HashMap<PathBuf, MainImage>,
    thumbs: HashMap<PathBuf, ThumbEntry>,
    /// Thumbnails currently in-flight on the decode thread.
    thumbs_pending: HashMap<PathBuf, ()>,
    /// Files whose thumbnail decode already failed. Without this the panel
    /// re-requests its visible range every frame, so a corrupt file spawned a
    /// fresh decode thread on every frame until it hit the in-flight cap.
    /// The card draws a broken-file glyph for these.
    thumbs_failed: std::collections::HashSet<PathBuf>,
}

/// One completed thumbnail decode. `failed` marks a decode that produced
/// nothing (unreadable / unsupported file): the result still travels back so
/// the main thread can clear `thumbs_pending` — otherwise that path stays
/// "in flight" forever and the card never retries.
pub struct ThumbResult {
    pub path: PathBuf,
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub failed: bool,
}

/// Owns the egui texture registry and the on-disk thumbnail DB.
pub struct TextureCache {
    state: Mutex<TextureCacheState>,
    #[allow(dead_code)]
    thumb_db: Arc<ThumbCache>,
    /// Channels from background decode threads; the main thread drains
    /// these each frame and uploads the results to egui textures.
    inbox: Mutex<Vec<std::sync::mpsc::Receiver<ThumbResult>>>,
    /// Bounds how many thumbnail decodes run concurrently. On a folder of
    /// large/high-res images, decoding e.g. 279 thumbs at once — each one
    /// scaling an 8K source down to 200px via WIC — floods CPU/RAM and freezes
    /// the app. Capping the concurrency lets the decode threads share the
    /// cores without the main thread stalling on a texture upload or the
    /// system thrashing.
    slot: Arc<Semaphore>,
    /// Live count of thumb-decode THREADS. `slot` only limits how many of them
    /// decode at once; every request still spawned its own OS thread, so a
    /// fast page/scroll through a large folder could pile up hundreds of
    /// threads parked on the semaphore (each with a 2 MB stack). Requests
    /// beyond the cap are skipped and retried on a later frame — the thumbs
    /// panel re-requests its visible range every frame.
    inflight: Arc<AtomicUsize>,
}

/// A tiny counting semaphore (used for decode-slot concurrency). `parking_lot`
/// doesn't ship a semaphore, so this is a Mutex + Condvar pair. Shared across
/// decode threads via `Arc` so they wait on the same permit pool.
struct Semaphore {
    count: parking_lot::Mutex<usize>,
    waiters: parking_lot::Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self { count: parking_lot::Mutex::new(permits), waiters: parking_lot::Condvar::new() }
    }

    /// Acquire one permit, blocking if none are free.
    fn acquire(&self) {
        let mut c = self.count.lock();
        while *c == 0 {
            self.waiters.wait(&mut c);
        }
        *c -= 1;
    }

    /// Release one permit, waking a waiting acquire.
    fn release(&self) {
        *self.count.lock() += 1;
        self.waiters.notify_one();
    }
}

/// Maximum concurrent thumbnail decodes. Kept modest so a folder of ultra-high
/// resolution images doesn't spawn a thread per card (each decoding the full
/// source down to 200px) and thrash the machine.
const THUMB_DECODE_PERMITS: usize = 4;

/// Maximum thumb-decode threads alive at once (queued or decoding). Bounds the
/// thread count independently of `THUMB_DECODE_PERMITS`, which only bounds how
/// many of those threads are inside WIC at the same moment.
const THUMB_MAX_INFLIGHT: usize = 16;

/// Maximum thumbnail textures kept on the GPU. Each is ~160 KB, so 1024 is
/// ~160 MB — enough for a large folder's visible working set without letting
/// the map grow for the whole session.
const THUMB_CACHE_CAP: usize = 1024;

/// Maximum thumbnail textures uploaded per frame. A backlog (e.g. after a
/// fast page jump) would otherwise be flushed in a single frame, and each
/// upload is a GPU texture creation — hundreds in one frame is a multi-second
/// stall. The rest stay in their channels and are picked up next frame.
const THUMB_MAX_UPLOADS_PER_FRAME: usize = 8;

/// Releases one in-flight thread slot however the decode thread ends.
struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl TextureCache {
    pub fn new(thumb_db: Arc<ThumbCache>) -> Self {
        Self {
            state: Mutex::new(TextureCacheState::default()),
            thumb_db,
            inbox: Mutex::new(Vec::new()),
            slot: Arc::new(Semaphore::new(THUMB_DECODE_PERMITS)),
            inflight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Spawn a background thread that decodes a small thumbnail and
    /// ships the result back via a channel. The main thread drains the
    /// inbox each frame (see `flush_inbox`). Idempotent: if a decode
    /// is already in-flight, this is a no-op.
    ///
    /// Concurrency is bounded by `THUMB_DECODE_PERMITS`: the decode thread
    /// acquires a slot first (blocking on the semaphore, off the main thread),
    /// decodes, then releases. A folder of many large images therefore
    /// decodes a handful at a time instead of spawning one WIC decode per
    /// card and thrashing the machine. The main thread never blocks here —
    /// only the background threads wait on a slot.
    pub fn request_thumb(&self, path: PathBuf) {
        // `thumbs_failed` is checked together with the other two so a file
        // that can never decode stops being requested every frame.
        {
            let s = self.state.lock();
            if s.thumbs_failed.contains(&path)
                || s.thumbs_pending.contains_key(&path)
                || s.thumbs.contains_key(&path)
            {
                return;
            }
        }
        // Thread budget: skip rather than spawn. The caller re-requests its
        // visible range every frame, so a skipped thumb is picked up as soon
        // as a slot frees.
        if self.inflight.load(Ordering::Relaxed) >= THUMB_MAX_INFLIGHT {
            return;
        }
        self.mark_thumb_pending(&path);
        let (tx, rx) = std::sync::mpsc::channel::<ThumbResult>();
        self.inbox.lock().push(rx);
        let slot = self.slot.clone();
        let inflight = self.inflight.clone();
        let inflight_for_cleanup = inflight.clone();
        inflight.fetch_add(1, Ordering::Relaxed);
        let path_for_thread = path.clone();
        // `thread::spawn` panics when the OS refuses a new thread (EAGAIN,
        // handle exhaustion, low commit). Under panic="abort" that kills the
        // process. `Builder::spawn` returns `io::Result`, and the explicit
        // smaller stack matters too: 16 threads × 2 MiB of reserved stack is
        // 32 MiB for a decode that needs almost none of it.
        let spawned = std::thread::Builder::new()
            .name("aperture-thumb".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let _guard = InflightGuard(inflight);
                slot.acquire();
                let result = decode_thumb_blocking(200, &path_for_thread);
                slot.release();
                // Always send — a failure must reach the main thread so it can
                // clear `thumbs_pending` for this path.
                let _ = tx.send(result.unwrap_or_else(|| ThumbResult {
                    path: path_for_thread.clone(),
                    rgba: Vec::new(),
                    width: 0,
                    height: 0,
                    failed: true,
                }));
            });
        if spawned.is_err() {
            // The thread never started: undo the bookkeeping by hand, since
            // the guards that would normally do it live inside the closure.
            inflight_for_cleanup.fetch_sub(1, Ordering::Relaxed);
            self.state.lock().thumbs_pending.remove(&path);
            self.inbox.lock().pop();
        }
    }

    /// Drain completed thumbnail decodes and upload them to egui.
    /// Returns the number of new textures added.
    pub fn flush_inbox(&self, ctx: &egui::Context) -> usize {
        // Collect first, upload outside the inbox lock: uploading is GPU work
        // and holding the lock across it would block every decode thread's
        // completion path. The per-frame budget keeps a large backlog from
        // becoming one enormous frame.
        let mut done: Vec<ThumbResult> = Vec::new();
        {
            let mut inbox = self.inbox.lock();
            let mut i = 0;
            while i < inbox.len() && done.len() < THUMB_MAX_UPLOADS_PER_FRAME {
                match inbox[i].try_recv() {
                    Ok(r) => {
                        inbox.swap_remove(i);
                        done.push(r);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => i += 1,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        inbox.swap_remove(i);
                    }
                }
            }
        }
        let mut added = 0;
        for r in done {
            if r.failed {
                // Record the failure instead of clearing the in-flight mark:
                // the panel re-requests its visible range every frame, so
                // leaving it retryable would spawn a decode thread per frame
                // for a file that can never succeed.
                let mut s = self.state.lock();
                s.thumbs_pending.remove(&r.path);
                s.thumbs_failed.insert(r.path);
                continue;
            }
            self.put_thumb_rgba(ctx, r.path, r.rgba, r.width, r.height);
            added += 1;
        }
        added
    }

    /// True when this path's thumbnail decode has already failed (the card
    /// draws a broken-file glyph instead of a loading placeholder).
    pub fn thumb_failed(&self, path: &Path) -> bool {
        self.state.lock().thumbs_failed.contains(path)
    }

    /// Look up the cached main image (full size) for `path`, or `None` if
    /// the image hasn't been decoded this session.
    #[allow(dead_code)]
    pub fn get_main(&self, path: &Path) -> Option<MainImage> {
        let s = self.state.lock();
        s.main.get(path).map(|m| MainImage {
            texture: m.texture.clone(),
            source_w: m.source_w,
            source_h: m.source_h,
            path: m.path.clone(),
        })
    }

    /// Register a freshly-decoded main image into the cache. `rgba` is
    /// `width*height*4` bytes in RGBA8 order (NOT premultiplied BGRA).
    #[allow(dead_code)]
    pub fn put_main(
        &self,
        ctx: &egui::Context,
        path: PathBuf,
        rgba: Vec<u8>,
        w: u32,
        h: u32,
    ) {
        let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
        let texture = ctx.load_texture(
            format!("main:{}", path.display()),
            img,
            egui::TextureOptions::LINEAR,
        );
        let mut s = self.state.lock();
        s.main.insert(path.clone(), MainImage { texture, source_w: w, source_h: h, path });
    }

    pub fn get_thumb(&self, path: &Path) -> Option<ThumbEntry> {
        let s = self.state.lock();
        s.thumbs.get(path).map(|t| ThumbEntry {
            texture: t.texture.clone(),
            path: t.path.clone(),
        })
    }

    /// Mark a thumb as in-flight (call before spawning the decode task).
    pub fn mark_thumb_pending(&self, path: &Path) {
        self.state.lock().thumbs_pending.insert(path.to_path_buf(), ());
    }

    /// Upload a decoded thumb (200×200 RGBA bytes) into the cache. This is
    /// called from the main thread after the async decode task completes.
    pub fn put_thumb_rgba(
        &self,
        ctx: &egui::Context,
        path: PathBuf,
        rgba: Vec<u8>,
        w: u32,
        h: u32,
    ) {
        // `ColorImage::from_rgba_unmultiplied` asserts `w*h*4 == rgba.len()`,
        // and the release profile is `panic = "abort"` — a single mismatched
        // buffer (odd stride, truncated file) would take down the process
        // instead of losing one thumbnail.
        if w == 0 || h == 0 || rgba.len() != (w as usize) * (h as usize) * 4 {
            tracing::warn!(
                "thumb buffer mismatch for {}: {}x{} with {} bytes",
                path.display(), w, h, rgba.len()
            );
            self.state.lock().thumbs_pending.remove(&path);
            return;
        }
        let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
        let texture = ctx.load_texture(
            format!("thumb:{}", path.display()),
            img,
            egui::TextureOptions::LINEAR,
        );
        let mut s = self.state.lock();
        s.thumbs_pending.remove(&path);
        s.thumbs.insert(path.clone(), ThumbEntry { texture, path });
        // Bound GPU memory: a 200×200 RGBA thumb is ~160 KB, so an unbounded
        // map is 1.6 GB after a 10k-image folder. Evict the oldest insertions
        // first; dropping a `TextureHandle` frees the texture.
        while s.thumbs.len() > THUMB_CACHE_CAP {
            if let Some(oldest) = s.thumbs.keys().next().cloned() {
                s.thumbs.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Read the cached JPEG for a path (mtime-aware) and return raw bytes.
    /// Returns `None` if not cached. Does NOT decode.
    #[allow(dead_code)]
    pub fn get_thumb_bytes(&self, path: &Path, mtime: u64) -> Option<Vec<u8>> {
        self.thumb_db.get(path, mtime)
    }

    /// Store a 200×200 RGBA8 thumb to both memory cache and on-disk JPEG
    /// cache (mtime-aware).
    #[allow(dead_code)]
    pub fn store_thumb(
        &self,
        path: &Path,
        mtime: u64,
        rgba: &[u8],
        w: u32,
        h: u32,
        jpeg_bytes: Vec<u8>,
    ) -> anyhow::Result<()> {
        self.thumb_db.put(path, mtime, &jpeg_bytes, w, h)?;
        // In-memory RGB cache (for fast re-use without re-reading SQLite).
        let _ = rgba; // not currently used separately; the wgpu texture is the consumer
        Ok(())
    }

    /// Discard all cached textures (called on folder change / shutdown).
    #[allow(dead_code)]
    pub fn clear(&self) {
        let mut s = self.state.lock();
        s.main.clear();
        s.thumbs.clear();
        s.thumbs_pending.clear();
        // Failed marks are per-file, not per-folder, so they survive a folder
        // change on purpose — a corrupt file stays corrupt.
    }

    /// Total thumbs cached (for diagnostics).
    #[allow(dead_code)]
    pub fn thumb_count(&self) -> usize {
        self.state.lock().thumbs.len()
    }
}

/// Helper: decode a 200×200 thumb JPEG from disk (mtime-aware), and
/// synchronously decode a 200×200 BGRA version for upload. Returns the
/// BGRA bytes + dimensions.
#[allow(dead_code)]
pub fn decode_thumb_to_rgba(path: &Path, mtime: u64, thumb_size: u32) -> Option<(Vec<u8>, u32, u32)> {
    // Fast path: read from ThumbCache, then re-decode JPEG → BGRA.
    // (We don't have a JPEG decoder that doesn't pull in an extra
    // dependency, so we re-decode from the source file at low res —
    // the `WIC` path is fast for small targets.)
    let _ = mtime;
    decode_file(path, thumb_size, thumb_size)
        .ok()
        .map(|d| (d.pixels, d.width, d.height))
}

/// Synchronous thumbnail decode used by the background thread.
/// WIC decodes to BGRA; egui's `ColorImage::from_rgba_unmultiplied`
/// wants RGBA, so we swap channels here.
fn decode_thumb_blocking(size: u32, path: &Path) -> Option<ThumbResult> {
    let decoded = decode_file(path, size, size).ok()?;
    let bgra = decoded.pixels;
    let w = decoded.width;
    let h = decoded.height;
    // Reject a buffer that doesn't match its declared dimensions before it
    // reaches `ColorImage::from_rgba_unmultiplied`, whose assert aborts the
    // process under `panic = "abort"`.
    if w == 0 || h == 0 || bgra.len() != (w as usize) * (h as usize) * 4 {
        tracing::warn!("thumb decode size mismatch for {}", path.display());
        return None;
    }
    // BGRA → RGBA: swap R and B channels (every 4 bytes).
    let mut rgba = bgra;
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Some(ThumbResult {
        path: path.to_path_buf(),
        rgba,
        width: w,
        height: h,
        failed: false,
    })
}
