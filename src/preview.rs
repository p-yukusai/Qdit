//! Asynchronous preview/scrub renderer.
//!
//! A dedicated worker owns the renderers and their decoders (see
//! `ff::DecoderPool`, which also recycles them between the scrub and preview
//! renderers). The UI only publishes the newest request - coalescing the ones in
//! between - and picks up finished frames, so a fast scrub never queues stale
//! work. Fast scrub requests render at half resolution with software decoding:
//! at those sizes decoder start-up dominates, so skipping hardware context
//! creation cuts latency.
//!
//! Only finished frames travel through this module; nothing decoded is kept
//! around. The renderers inside the worker keep their decoders warm and those
//! release their processes and buffers on their own once they go idle.

use crate::assets::AssetCache;
use crate::model::Project;
use crate::render::TimelineRenderer;
use crossbeam_channel::{Receiver, unbounded};
use parking_lot::{Condvar, Mutex};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct PreviewResult {
    pub frame: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub t: f64,
    pub token: u64,
    pub error: Option<String>,
}

struct PreviewRequest {
    project: Arc<Project>,
    revision: u64,
    t: f64,
    width: u32,
    height: u32,
    token: u64,
    decode: Option<Vec<String>>,
    fast: bool,
    reset: bool,
}

pub struct PreviewWorker {
    slot: Arc<(Mutex<Option<PreviewRequest>>, Condvar)>,
    stop: Arc<AtomicBool>,
    results: Receiver<PreviewResult>,
    next_token: AtomicU64,
}

impl PreviewWorker {
    pub fn new(assets: Arc<AssetCache>) -> Self {
        let slot: Arc<(Mutex<Option<PreviewRequest>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = unbounded();

        {
            let slot = slot.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut fast_renderer: Option<TimelineRenderer> = None;
                let mut fine_renderer: Option<TimelineRenderer> = None;
                let mut cached_revision: Option<u64> = None;
                let mut cached_project: Option<Arc<Project>> = None;
                loop {
                    let request = {
                        let (lock, cv) = &*slot;
                        let mut guard = lock.lock();
                        while guard.is_none() && !stop.load(Ordering::Relaxed) {
                            cv.wait(&mut guard);
                        }
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        guard.take()
                    };
                    let Some(request) = request else { continue };

                    let renderer_slot = if request.fast {
                        &mut fast_renderer
                    } else {
                        &mut fine_renderer
                    };
                    let renderer = renderer_slot.get_or_insert_with(|| {
                        TimelineRenderer::new(
                            request.project.tracks.len(),
                            request.width,
                            request.height,
                        )
                    });
                    if request.reset {
                        renderer.reset();
                    }
                    renderer.set_size(request.width, request.height);

                    // Reuse the project snapshot while the document is unchanged.
                    if cached_revision != Some(request.revision) {
                        cached_revision = Some(request.revision);
                        cached_project = Some(request.project.clone());
                    }
                    let project = cached_project.clone().unwrap_or(request.project.clone());

                    let decode = if request.fast {
                        None
                    } else {
                        request.decode.as_deref()
                    };
                    let result = renderer.render(&project, &assets, request.t, decode);
                    let payload = match result {
                        Ok(frame) => PreviewResult {
                            frame,
                            width: request.width,
                            height: request.height,
                            t: request.t,
                            token: request.token,
                            error: None,
                        },
                        Err(err) => PreviewResult {
                            frame: Vec::new(),
                            width: request.width,
                            height: request.height,
                            t: request.t,
                            token: request.token,
                            error: Some(format!("{err:#}")),
                        },
                    };
                    if tx.send(payload).is_err() {
                        return;
                    }
                }
            });
        }

        Self {
            slot,
            stop,
            results: rx,
            next_token: AtomicU64::new(1),
        }
    }

    /// Publish a request. Only the newest one is kept, so rapid scrubbing never
    /// queues up stale frames.
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &self,
        project: &Project,
        revision: u64,
        t: f64,
        width: u32,
        height: u32,
        decode: Option<Vec<String>>,
        fast: bool,
        reset: bool,
    ) -> u64 {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let request = PreviewRequest {
            project: Arc::new(project.clone()),
            revision,
            t,
            width: width.max(2) & !1,
            height: height.max(2) & !1,
            token,
            decode,
            fast,
            reset,
        };
        let (lock, cv) = &*self.slot;
        *lock.lock() = Some(request);
        cv.notify_one();
        token
    }

    pub fn try_recv(&self) -> Option<PreviewResult> {
        self.results.try_recv().ok()
    }
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let (lock, cv) = &*self.slot;
        *lock.lock() = None;
        cv.notify_all();
    }
}
