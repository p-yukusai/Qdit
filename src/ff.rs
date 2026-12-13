//! Thin, dependency-free wrappers around the FFmpeg command line tools.
//!
//! Everything here is cross-platform: binaries are discovered on `PATH` (or via
//! `QDIT_FFMPEG` / `QDIT_FFPROBE` / `QDIT_FFPLAY` overrides) and the exact same
//! raw-frame plumbing works on Windows, macOS and Linux. Platform specifics
//! (console window suppression, hardware acceleration arguments) are gated
//! behind `cfg` in `platform.rs` / `hw.rs`.

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, TryRecvError, after, select, unbounded};
use parking_lot::Mutex;
use serde_json::Value;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// Create a `Command` with platform appropriate defaults.
pub fn app_cmd(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Do not flash console windows when spawning encoder/decoder processes.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    cmd
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn embedded_blob(tool: &str) -> Option<(&'static [u8], &'static str, &'static str)> {
    #[cfg(qdit_embed_ffmpeg)]
    if tool == "ffmpeg" {
        return Some((
            include_bytes!(env!("QDIT_EMBED_FFMPEG_PATH")),
            env!("QDIT_EMBED_FFMPEG_VERSION"),
            option_env!("QDIT_EMBED_FFMPEG_CODEC").unwrap_or("deflate"),
        ));
    }
    #[cfg(qdit_embed_ffprobe)]
    if tool == "ffprobe" {
        return Some((
            include_bytes!(env!("QDIT_EMBED_FFPROBE_PATH")),
            env!("QDIT_EMBED_FFPROBE_VERSION"),
            option_env!("QDIT_EMBED_FFPROBE_CODEC").unwrap_or("deflate"),
        ));
    }
    #[cfg(qdit_embed_ffplay)]
    if tool == "ffplay" {
        return Some((
            include_bytes!(env!("QDIT_EMBED_FFPLAY_PATH")),
            env!("QDIT_EMBED_FFPLAY_VERSION"),
            option_env!("QDIT_EMBED_FFPLAY_CODEC").unwrap_or("deflate"),
        ));
    }
    let _ = tool;
    None
}

/// Inflate an embedded, statically built tool into the cache directory.
fn extract_embedded(tool: &str) -> Option<PathBuf> {
    let (data, version, codec) = embedded_blob(tool)?;
    let dir = crate::dirs::cache_dir().join("ffmpeg-bin").join(version);
    let file = dir.join(if cfg!(windows) {
        format!("{tool}.exe")
    } else {
        tool.to_string()
    });
    let marker = dir.join(format!("{tool}.ok"));
    if marker.is_file() {
        if let (Ok(meta), Ok(text)) = (std::fs::metadata(&file), std::fs::read_to_string(&marker)) {
            if meta.len() > 0 && text.trim().parse::<u64>().ok() == Some(meta.len()) {
                return Some(file);
            }
        }
    }
    std::fs::create_dir_all(&dir).ok()?;
    let tmp = dir.join(format!("{tool}.part"));
    let _ = std::fs::remove_file(&tmp);
    let copied = (|| -> std::io::Result<u64> {
        let out = std::fs::File::create(&tmp)?;
        let mut writer = std::io::BufWriter::with_capacity(1 << 20, out);
        if codec == "xz" {
            let mut reader = std::io::Cursor::new(data);
            lzma_rs::xz_decompress(&mut reader, &mut writer).map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("xz decompression failed: {err}"),
                )
            })?;
        } else {
            let mut reader = flate2::read::DeflateDecoder::new(data);
            std::io::copy(&mut reader, &mut writer)?;
        }
        writer.flush()?;
        Ok(writer.get_ref().metadata()?.len())
    })();
    match copied {
        Ok(size) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
            }
            std::fs::rename(&tmp, &file).ok()?;
            let _ = std::fs::write(&marker, size.to_string());
            Some(file)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            eprintln!("could not unpack embedded {tool}: {err}");
            None
        }
    }
}

/// Locate an executable: env override, then the embedded static build, then `PATH`.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    if let Ok(overridden) = std::env::var(format!("QDIT_{}", name.to_uppercase())) {
        let path = PathBuf::from(overridden);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(embedded) = extract_embedded(name) {
        return Some(embedded);
    }
    let file = exe_name(name);
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(&file);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

static FFMPEG: LazyLock<Option<PathBuf>> = LazyLock::new(|| find_tool("ffmpeg"));
static FFPROBE: LazyLock<Option<PathBuf>> = LazyLock::new(|| find_tool("ffprobe"));
static FFPLAY: LazyLock<Option<PathBuf>> = LazyLock::new(|| find_tool("ffplay"));

pub fn ffmpeg() -> Result<PathBuf> {
    FFMPEG.clone().ok_or_else(|| {
        anyhow!("ffmpeg was not found on PATH. Install FFmpeg or set QDIT_FFMPEG to its path.")
    })
}

pub fn ffprobe() -> Result<PathBuf> {
    FFPROBE.clone().ok_or_else(|| {
        anyhow!("ffprobe was not found on PATH. Install FFmpeg or set QDIT_FFPROBE.")
    })
}

pub fn ffplay() -> Option<PathBuf> {
    FFPLAY.clone()
}

/// Run a command to completion, returning stdout.
pub fn run_capture(program: &Path, args: &[&str]) -> Result<String> {
    let output = app_cmd(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to run {}", program.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{} {:?} failed ({}): {}",
            program.display(),
            args.first().unwrap_or(&""),
            output.status,
            stderr.lines().take(6).collect::<Vec<_>>().join(" | ")
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn run_text(program: &Path, args: &[&str]) -> Result<String> {
    let output = app_cmd(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to run {}", program.display()))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(text)
}

fn secs(value: f64) -> String {
    // Fixed precision keeps argument lists stable and avoids locale surprises.
    format!("{value:.6}")
}

// ---------------------------------------------------------------------------
// Streaming video decoders
// ---------------------------------------------------------------------------
//
// Every video track used to own a raw pipe reader and open a fresh FFmpeg
// process whenever the playback position jumped, a clip changed or a preview
// resolution changed. That is a lot of process churn for what is, in the end, a
// sequential read from a file.
//
// A `VideoStream` instead keeps one decoder thread per live stream and streams
// the file from disk as it is needed:
//
// * the decode thread reads ahead exactly one frame, so decoding overlaps
//   compositing instead of serialising with it;
// * frames travel as recycled buffers (two per stream, and only more if a caller
//   holds on to frames) so steady state playback does not allocate at all and
//   the memory a stream costs does not depend on the length of the source or the
//   timeline;
// * a request the stream cannot serve by decoding forward (a backwards scrub,
//   a loop wrap, a jump far ahead) restarts the decoder at the target instead
//   of decoding through the gap;
// * an idle stream parks: it drops its process, its buffers and the frame on
//   screen, and restarts itself on the next request, so a paused editor keeps no
//   decoder process alive and no decoder memory resident;
// * `DecoderPool` hands warm streams back out, so the several renderers in the
//   editor (fast scrub, full quality preview, export) share one decoder set
//   instead of running one copy each.

/// Frames a decoder keeps alive at once: the one on screen and the one queued
/// for the next request. Buffers are recycled between those slots, so a stream
/// costs a fixed few megabytes no matter how long the source is.
const STREAM_FRAMES: usize = 2;
/// Extra buffers a stream may allocate when a caller holds frames for longer
/// than one frame period, instead of stalling the decoder.
const STREAM_FRAMES_MAX: usize = 5;
/// How long a decoder waits for a buffer before granting itself another one.
const STALL_WAIT: Duration = Duration::from_millis(250);
/// Idle decoders release their process and buffers. The next request simply
/// restarts the stream, so pausing the editor costs nothing.
const IDLE_PARK: Duration = Duration::from_secs(3);
/// Frames a decoder may decode through to catch up with the clock. Beyond this
/// a seek is cheaper than decoding the gap.
const SKIP_FRAMES: f64 = 90.0;

/// Identity of a decoder configuration.
///
/// Two equal specs describe byte identical FFmpeg command lines, so their
/// decoders are interchangeable and can be shared through [`DecoderPool`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StreamSpec {
    pub path: PathBuf,
    /// Size of the BGRA frames the decoder produces.
    pub width: u32,
    pub height: u32,
    /// FFmpeg filter chain that scales/fits the source into `width`x`height`.
    pub chain: String,
    /// Output frame rate, formatted exactly as it appears in the filter so the
    /// command line is stable across runs.
    pub fps: String,
    /// Hardware decode arguments; empty means software decoding.
    pub hw: Vec<String>,
    /// When set, the decoder loops the input itself (`-stream_loop -1`), with
    /// this period in milliseconds. A looping clip then needs one process and
    /// no seeks for its whole lifetime, which is what makes short loops (GIFs,
    /// stingers) play without a hitch.
    pub loop_ms: Option<u32>,
}

impl StreamSpec {
    pub fn new(
        path: &Path,
        width: u32,
        height: u32,
        chain: &str,
        fps: f32,
        hw: Option<&[String]>,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            width,
            height,
            chain: chain.to_string(),
            fps: format!("{fps:.6}"),
            hw: hw.map(|args| args.to_vec()).unwrap_or_default(),
            loop_ms: None,
        }
    }

    /// Decode this stream as an endlessly looping source with a period of
    /// `seconds`. Frame times are then labelled on a monotonic grid that keeps
    /// increasing past every wrap.
    pub fn with_loop(mut self, seconds: f64) -> Self {
        if seconds.is_finite() && seconds > 0.01 {
            self.loop_ms = Some((seconds * 1000.0).round().max(10.0) as u32);
        }
        self
    }

    /// Loop period in seconds, when this stream loops inside FFmpeg.
    pub fn loop_seconds(&self) -> Option<f64> {
        self.loop_ms.map(|ms| ms as f64 / 1000.0)
    }

    /// The same stream decoded in software.
    pub fn without_hardware(&self) -> Self {
        Self {
            hw: Vec::new(),
            ..self.clone()
        }
    }

    fn frame_bytes(&self) -> usize {
        (self.width as usize) * (self.height as usize) * 4
    }

    /// Source seconds between two decoded frames.
    pub fn step(&self) -> f64 {
        let fps = self.fps.parse::<f64>().unwrap_or(30.0);
        1.0 / fps.clamp(1.0, 240.0)
    }

    fn filter(&self) -> String {
        format!("{},fps={},format=bgra", self.chain, self.fps)
    }
}

/// One decoded frame, holding on to the buffer it should be recycled into.
///
/// The drop keeps the allocation inside the decoder: during playback the same
/// two buffers cycle through the pipeline for the whole session.
pub struct VideoFrame {
    data: Vec<u8>,
    recycle: Option<Sender<Vec<u8>>>,
}

impl VideoFrame {
    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for VideoFrame {
    fn drop(&mut self) {
        if let Some(recycle) = self.recycle.take() {
            let data = std::mem::take(&mut self.data);
            let _ = recycle.send(data);
        }
    }
}

/// One FFmpeg process producing raw frames for a single stream.
struct Decoder {
    child: Child,
    stdout: ChildStdout,
}

impl Decoder {
    fn open(spec: &StreamSpec, start: f64) -> Result<Self> {
        let ffmpeg = ffmpeg()?;
        let mut cmd = app_cmd(&ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
        if !spec.hw.is_empty() {
            cmd.args(&spec.hw);
        }
        if spec.loop_ms.is_some() {
            // The demuxer restarts the file itself: no process restart and no
            // seek at every wrap.
            cmd.args(["-stream_loop", "-1"]);
        } else {
            cmd.arg("-ss").arg(secs(start.max(0.0)));
        }
        cmd.arg("-i")
            .arg(&spec.path)
            .args(["-an", "-sn", "-dn", "-vf", &spec.filter()])
            .args(["-f", "rawvideo", "-pix_fmt", "bgra", "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to start decoder for {}", spec.path.display()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("decoder produced no stdout"))?;
        Ok(Self { child, stdout })
    }

    /// Read exactly one frame. `Ok(false)` means the source ended.
    fn read(&mut self, frame: &mut [u8]) -> Result<bool> {
        match self.stdout.read_exact(frame) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
            Err(err) => Err(err).context("decode pipe read failed"),
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Killing closes the pipe, which is what makes the process exit even
        // when it is blocked writing a frame nobody is reading.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Commands the calling thread sends to a decoder thread.
enum Request {
    Seek { generation: u64, start: f64 },
    Close,
}

/// Messages a decoder thread sends back to its stream.
enum Delivery {
    Frame {
        generation: u64,
        time: f64,
        data: Vec<u8>,
    },
    /// The source ended; the stream holds its last frame until it is seeked.
    End { generation: u64 },
    /// The decoder parked itself while idle and needs a new position.
    Parked { generation: u64 },
}

/// Account for buffers that were dropped for good.
fn release_buffers(live: &AtomicUsize, count: usize) {
    if count == 0 {
        return;
    }
    let _ = live.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
        Some(current.saturating_sub(count))
    });
}

enum NextBuffer {
    Buffer(Vec<u8>),
    Seek { generation: u64, start: f64 },
    Park,
    Stop,
}

/// Fetch a buffer to decode into, waiting for a recycled one when the stream is
/// already using all of them. This wait is what bounds a stream's memory: the
/// decoder thread simply cannot get ahead of the frames the caller released.
///
/// `live` counts the buffers that exist for this stream, wherever they are: in
/// the decoder's pool, in the caller's hands, or on their way back.
fn take_buffer(
    frame_bytes: usize,
    pool: &mut Vec<Vec<u8>>,
    live: &AtomicUsize,
    recycled: &Receiver<Vec<u8>>,
    ctl: &Receiver<Request>,
    idle: Instant,
) -> NextBuffer {
    loop {
        if let Some(buffer) = pool.pop() {
            return NextBuffer::Buffer(buffer);
        }
        if live.load(Ordering::Relaxed) < STREAM_FRAMES {
            live.fetch_add(1, Ordering::Relaxed);
            return NextBuffer::Buffer(vec![0u8; frame_bytes]);
        }
        let idle_left = IDLE_PARK.saturating_sub(idle.elapsed());
        select! {
            recv(recycled) -> message => match message {
                Ok(buffer) => pool.push(buffer),
                Err(_) => return NextBuffer::Stop,
            },
            recv(ctl) -> message => match message {
                Ok(Request::Seek { generation, start }) => return NextBuffer::Seek { generation, start },
                _ => return NextBuffer::Stop,
            },
            recv(after(idle_left.min(STALL_WAIT))) -> _ => {
                // Nothing came back: either a caller is holding on to frames for
                // longer than a frame period, or the stream is idle.
                if idle.elapsed() >= IDLE_PARK {
                    return NextBuffer::Park;
                }
                if live.load(Ordering::Relaxed) < STREAM_FRAMES_MAX {
                    live.fetch_add(1, Ordering::Relaxed);
                    return NextBuffer::Buffer(vec![0u8; frame_bytes]);
                }
            }
        }
    }
}

/// What the decoder thread should do after waiting for the caller.
enum Step {
    /// The caller wants the next frame.
    Wanted,
    /// The caller moved on; decode from here instead.
    Seek { generation: u64, start: f64 },
    /// Nothing came back for a while: park.
    Park,
    /// The stream was dropped.
    Stop,
}

/// Wait until the caller asks for another frame.
///
/// Frames are only handed over on demand, which is what keeps a stream's memory
/// flat: at rest the decoder thread holds at most the frame it just decoded,
/// and a parked stream holds nothing at all.
fn wait_for_demand(
    demand: &Receiver<()>,
    ctl: &Receiver<Request>,
    idle: Instant,
    credits: &mut usize,
) -> Step {
    loop {
        if *credits > 0 {
            *credits -= 1;
            return Step::Wanted;
        }
        let idle_left = IDLE_PARK.saturating_sub(idle.elapsed());
        select! {
            recv(demand) -> message => match message {
                Ok(()) => *credits += 1,
                Err(_) => return Step::Stop,
            },
            recv(ctl) -> message => match message {
                Ok(Request::Seek { generation, start }) => return Step::Seek { generation, start },
                _ => return Step::Stop,
            },
            recv(after(idle_left)) -> _ => {
                if idle.elapsed() >= IDLE_PARK {
                    return Step::Park;
                }
            }
        }
    }
}

/// Release the process, every buffer and the frame on screen, then wait for the
/// caller to ask for a new position.
#[allow(clippy::too_many_arguments)]
fn park(
    ctl: &Receiver<Request>,
    demand: &Receiver<()>,
    recycled: &Receiver<Vec<u8>>,
    out: &Sender<Delivery>,
    generation: u64,
    pool: &mut Vec<Vec<u8>>,
    live: &AtomicUsize,
    last: &Mutex<LastFrame>,
    credits: &mut usize,
    decoder: Decoder,
) -> Step {
    // Killing the process is the point of parking: an idle stream must not keep
    // a decoder (and its frame pools) alive.
    drop(decoder);
    release_buffers(live, pool.len());
    // `clear` would keep the allocations; the point is to hand the memory back
    // while the stream is idle.
    pool.clear();
    pool.shrink_to_fit();
    *last.lock() = LastFrame::default();
    *credits = credits.saturating_sub(1);
    let _ = out.send(Delivery::Parked { generation });
    loop {
        select! {
            recv(ctl) -> message => match message {
                Ok(Request::Seek { generation, start }) => {
                    return Step::Seek { generation, start };
                }
                _ => return Step::Stop,
            },
            recv(recycled) -> message => match message {
                // Buffers the caller released are dropped, not kept: a parked
                // stream owns no memory.
                Ok(_) => release_buffers(live, 1),
                Err(_) => return Step::Stop,
            },
            recv(demand) -> message => match message {
                Ok(()) => *credits += 1,
                Err(_) => return Step::Stop,
            },
        }
    }
}

/// Body of a decoder thread: stream frames until the caller asks for a new
/// position, the source ends, or the stream goes idle.
#[allow(clippy::too_many_arguments)]
fn decode_thread(
    spec: StreamSpec,
    ctl: Receiver<Request>,
    demand: Receiver<()>,
    out: Sender<Delivery>,
    recycled: Receiver<Vec<u8>>,
    position: Arc<AtomicU64>,
    live: Arc<AtomicUsize>,
    last: Arc<Mutex<LastFrame>>,
    error: Arc<Mutex<Option<String>>>,
) {
    let frame_bytes = spec.frame_bytes();
    let step = spec.step();
    let mut pool: Vec<Vec<u8>> = Vec::new();
    // Frames the caller asked for but has not received yet.
    let mut credits = 0usize;
    // A position handed over by the loop below, so it does not have to be pushed
    // back through the command channel.
    let mut seeked: Option<(u64, f64)> = None;
    'decode: loop {
        let (generation, start) = match seeked.take() {
            Some(next) => next,
            None => match ctl.recv() {
                Ok(Request::Seek { generation, start }) => (generation, start),
                _ => return,
            },
        };
        let mut decoder = match Decoder::open(&spec, start) {
            Ok(decoder) => decoder,
            Err(err) => {
                *error.lock() = Some(format!("{err:#}"));
                let _ = out.send(Delivery::End { generation });
                continue 'decode;
            }
        };
        let mut time = start.max(0.0);
        // Decoded frame waiting for the caller to ask for it.
        let mut ready: Option<Vec<u8>> = None;
        let mut idle = Instant::now();
        position.store(time.to_bits(), Ordering::Relaxed);
        loop {
            if let Some(frame) = ready.take() {
                match wait_for_demand(&demand, &ctl, idle, &mut credits) {
                    Step::Wanted => {
                        if out
                            .send(Delivery::Frame {
                                generation,
                                time,
                                data: frame,
                            })
                            .is_err()
                        {
                            return;
                        }
                        time += step;
                        idle = Instant::now();
                    }
                    Step::Seek {
                        generation: next,
                        start,
                    } => {
                        pool.push(frame);
                        seeked = Some((next, start));
                        continue 'decode;
                    }
                    Step::Park => {
                        pool.push(frame);
                        match park(
                            &ctl,
                            &demand,
                            &recycled,
                            &out,
                            generation,
                            &mut pool,
                            &live,
                            &last,
                            &mut credits,
                            decoder,
                        ) {
                            Step::Seek {
                                generation: next,
                                start,
                            } => {
                                seeked = Some((next, start));
                                continue 'decode;
                            }
                            _ => return,
                        }
                    }
                    Step::Stop => return,
                }
            }
            // Reclaim returned buffers and pick up a new position before
            // spending a decode on one nobody is waiting for any more.
            pool.extend(recycled.try_iter());
            match ctl.try_recv() {
                Ok(Request::Seek {
                    generation: next,
                    start,
                }) => {
                    seeked = Some((next, start));
                    continue 'decode;
                }
                Err(TryRecvError::Empty) => {}
                Ok(Request::Close) | Err(TryRecvError::Disconnected) => return,
            }
            let mut buffer = match take_buffer(frame_bytes, &mut pool, &live, &recycled, &ctl, idle)
            {
                NextBuffer::Buffer(buffer) => buffer,
                NextBuffer::Seek {
                    generation: next,
                    start,
                } => {
                    seeked = Some((next, start));
                    continue 'decode;
                }
                NextBuffer::Park => {
                    match park(
                        &ctl,
                        &demand,
                        &recycled,
                        &out,
                        generation,
                        &mut pool,
                        &live,
                        &last,
                        &mut credits,
                        decoder,
                    ) {
                        Step::Seek {
                            generation: next,
                            start,
                        } => {
                            seeked = Some((next, start));
                            continue 'decode;
                        }
                        _ => return,
                    }
                }
                NextBuffer::Stop => return,
            };
            match decoder.read(&mut buffer) {
                Ok(true) => {}
                Ok(false) => {
                    // The source ended. The caller keeps seeing its last frame;
                    // a new position restarts the decoder.
                    pool.push(buffer);
                    position.store(time.to_bits(), Ordering::Relaxed);
                    credits = credits.saturating_sub(1);
                    let _ = out.send(Delivery::End { generation });
                    continue 'decode;
                }
                Err(err) => {
                    *error.lock() = Some(format!("{err:#}"));
                    pool.push(buffer);
                    credits = credits.saturating_sub(1);
                    let _ = out.send(Delivery::End { generation });
                    continue 'decode;
                }
            }
            position.store((time + step).to_bits(), Ordering::Relaxed);
            ready = Some(buffer);
        }
    }
}

/// The frame a stream last produced, kept for the frames that follow it: a
/// repeat request is served from it and a source that ended keeps showing it.
///
/// The decoder thread shares the slot so an idle stream can release the frame
/// (and with it the buffer) while nobody is rendering.
struct LastFrame {
    frame: Option<Arc<VideoFrame>>,
    time: f64,
}

impl Default for LastFrame {
    fn default() -> Self {
        Self {
            frame: None,
            time: f64::NEG_INFINITY,
        }
    }
}

/// A video stream decoded on its own thread, addressed by source time.
pub struct VideoStream {
    spec: StreamSpec,
    generation: u64,
    eof: bool,
    last: Arc<Mutex<LastFrame>>,
    ctl: Sender<Request>,
    /// Asks the decoder for one more frame. Decoding is demand driven so the
    /// stream never holds a frame nobody asked for.
    demand: Sender<()>,
    inbound: Receiver<Delivery>,
    recycled: Sender<Vec<u8>>,
    position: Arc<AtomicU64>,
    #[cfg_attr(not(test), allow(dead_code))]
    live: Arc<AtomicUsize>,
    error: Arc<Mutex<Option<String>>>,
}

impl VideoStream {
    /// Start decoding `spec` at `start` seconds.
    pub fn open(spec: StreamSpec, start: f64) -> Result<Self> {
        let frame_bytes = spec.frame_bytes();
        if frame_bytes == 0 {
            bail!("refusing to decode into a zero-sized frame");
        }
        ffmpeg()?;
        let start = start.max(0.0);
        let (ctl, ctl_rx) = unbounded();
        let (demand, demand_rx) = unbounded();
        let (frame_tx, inbound) = unbounded();
        let (recycled, recycled_rx) = unbounded();
        let position = Arc::new(AtomicU64::new(start.to_bits()));
        let live = Arc::new(AtomicUsize::new(0));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        // The first position travels as a command like every later one, so the
        // decoder thread only needs one entry point.
        let _ = ctl.send(Request::Seek {
            generation: 0,
            start,
        });
        let last: Arc<Mutex<LastFrame>> = Arc::new(Mutex::new(LastFrame::default()));
        let thread_spec = spec.clone();
        let thread_position = position.clone();
        let thread_live = live.clone();
        let thread_last = last.clone();
        let thread_error = error.clone();
        std::thread::Builder::new()
            .name("qdit-decode".to_string())
            .spawn(move || {
                decode_thread(
                    thread_spec,
                    ctl_rx,
                    demand_rx,
                    frame_tx,
                    recycled_rx,
                    thread_position,
                    thread_live,
                    thread_last,
                    thread_error,
                )
            })
            .context("could not start the decode thread")?;
        Ok(Self {
            spec,
            generation: 0,
            eof: false,
            last,
            ctl,
            demand,
            inbound,
            recycled,
            position,
            live,
            error,
        })
    }

    pub fn spec(&self) -> &StreamSpec {
        &self.spec
    }

    /// Display time of the next frame the decoder will produce.
    pub fn position(&self) -> f64 {
        f64::from_bits(self.position.load(Ordering::Relaxed))
    }

    /// Buffers that currently exist for this stream. Two in steady state and
    /// zero while parked; the tests use it to prove that playback recycles
    /// instead of allocating per frame.
    #[cfg(test)]
    pub fn buffers_allocated(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// Decoder time between two frames.
    fn step(&self) -> f64 {
        self.spec.step()
    }

    /// Lift a wrapped loop position into the decoder's monotonic label space.
    fn lift_into_loop(&self, source_time: f64) -> f64 {
        let Some(loop_len) = self.spec.loop_seconds() else {
            return source_time;
        };
        let (has_frame, last_time) = {
            let last = self.last.lock();
            (last.frame.is_some(), last.time)
        };
        if !has_frame {
            return source_time;
        }
        // The iteration whose position is at or just after the frame on screen;
        // a wrap is simply the next iteration.
        let cycles = ((last_time - source_time) / loop_len).ceil();
        source_time + cycles.max(0.0) * loop_len
    }

    /// Restart the decoder at `start`.
    pub fn seek(&mut self, start: f64) -> Result<()> {
        // A looping decoder always restarts at the beginning of the loop; any
        // position inside it is reached by decoding forward.
        let start = if self.spec.loop_ms.is_some() {
            0.0
        } else {
            start.max(0.0)
        };
        self.generation = self.generation.wrapping_add(1);
        self.eof = false;
        *self.last.lock() = LastFrame::default();
        self.error.lock().take();
        for delivery in self.inbound.try_iter() {
            if let Delivery::Frame { data, .. } = delivery {
                let _ = self.recycled.send(data);
            }
        }
        self.position.store(start.to_bits(), Ordering::Relaxed);
        self.ctl
            .send(Request::Seek {
                generation: self.generation,
                start,
            })
            .map_err(|_| anyhow!("the decoder stopped unexpectedly"))?;
        Ok(())
    }

    /// Whether this stream can produce the frame for `source_time` without
    /// restarting: decoding forward only, and not so far ahead that seeking is
    /// cheaper. `frame_at` and the renderer's prefetch both use this, so they
    /// never disagree about when a stream has to be replaced.
    pub fn can_serve(&self, source_time: f64) -> bool {
        let step = self.step();
        let half = step * 0.5;
        // A looping decoder keeps going for ever, so there is no forward limit.
        let window = match self.spec.loop_ms {
            Some(_) => f64::INFINITY,
            None => SKIP_FRAMES * step,
        };
        let (has_frame, last_time) = {
            let last = self.last.lock();
            (last.frame.is_some(), last.time)
        };
        if has_frame && source_time >= last_time - half {
            // Forward: keep decoding, and at the end of the source keep showing
            // the last frame.
            return self.eof || source_time <= last_time + step + window;
        }
        if has_frame {
            return false;
        }
        // Nothing handed out yet: the pump may already hold the frame at the
        // current position, so the target may sit up to two frames behind it.
        let next = self.position();
        !self.eof && source_time >= next - step * 2.0 && source_time <= next + window
    }

    /// The frame that belongs on screen at `source_time`.
    ///
    /// Frames the clock already passed are dropped (their buffers go straight
    /// back to the decoder), a repeat request is served from the frame already
    /// decoded, and a request the stream cannot reach by decoding forward
    /// restarts the decoder at the target.
    pub fn frame_at(&mut self, source_time: f64) -> Result<Option<Arc<VideoFrame>>> {
        // A looping clip asks for a wrapped position (0..loop length); the
        // decoder's frames are labelled on a grid that keeps counting, so the
        // request is lifted into the iteration that comes next.
        let source_time = self.lift_into_loop(source_time);
        let half = self.step() * 0.5;
        {
            let last = self.last.lock();
            if let Some(frame) = last.frame.as_ref()
                && source_time >= last.time - half
                && source_time <= last.time + half
            {
                return Ok(Some(frame.clone()));
            }
            if self.eof && source_time >= last.time - half {
                // The source ended: keep showing its last frame unless the
                // request wrapped around (looping clips) or went backwards.
                return Ok(last.frame.clone());
            }
        }
        if !self.can_serve(source_time) {
            self.seek(source_time)?;
        }
        loop {
            // One request per frame: the decoder answers exactly these.
            let _ = self.demand.send(());
            let delivery = self.inbound.recv().map_err(|_| {
                let detail = self.error.lock().take();
                match detail {
                    Some(err) => anyhow!(err),
                    None => anyhow!("the decoder stopped unexpectedly"),
                }
            })?;
            match delivery {
                Delivery::Frame {
                    generation,
                    time,
                    data,
                } => {
                    if generation != self.generation || time + half < source_time {
                        let _ = self.recycled.send(data);
                        continue;
                    }
                    let frame = Arc::new(VideoFrame {
                        data,
                        recycle: Some(self.recycled.clone()),
                    });
                    *self.last.lock() = LastFrame {
                        frame: Some(frame.clone()),
                        time,
                    };
                    return Ok(Some(frame));
                }
                Delivery::End { generation } => {
                    if generation != self.generation {
                        continue;
                    }
                    self.eof = true;
                    if let Some(err) = self.error.lock().take() {
                        return Err(anyhow!(err));
                    }
                    return Ok(self.last.lock().frame.clone());
                }
                Delivery::Parked { generation } => {
                    if generation != self.generation {
                        continue;
                    }
                    self.seek(source_time)?;
                }
            }
        }
    }
}

impl Drop for VideoStream {
    fn drop(&mut self) {
        // The decoder thread kills its own process and exits on this.
        let _ = self.ctl.send(Request::Close);
    }
}

/// Streams handed back by finished renders, so the next request for the same
/// source reuses the running decoder instead of spawning another process.
pub struct DecoderPool {
    idle: Mutex<Vec<IdleStream>>,
}

struct IdleStream {
    stream: VideoStream,
    since: Instant,
}

/// How many decoders stay warm for a later request.
const POOL_LIMIT: usize = 3;
/// Decoders parked this long are dropped entirely; their thread exits and no
/// process, buffer or frame is left behind.
const POOL_LIFETIME: Duration = Duration::from_secs(30);

impl DecoderPool {
    /// Take a decoder for `spec`, starting at `start` when none is warm.
    pub fn acquire(&self, spec: &StreamSpec, start: f64) -> Result<VideoStream> {
        self.prune();
        let warm = {
            let mut idle = self.idle.lock();
            idle.iter()
                .position(|entry| entry.stream.spec() == spec)
                .map(|index| idle.swap_remove(index).stream)
        };
        match warm {
            Some(stream) => Ok(stream),
            None => VideoStream::open(spec.clone(), start),
        }
    }

    /// Hand a decoder back for reuse.
    pub fn release(&self, stream: VideoStream) {
        self.prune();
        let mut idle = self.idle.lock();
        if idle.len() < POOL_LIMIT {
            idle.push(IdleStream {
                stream,
                since: Instant::now(),
            });
        }
    }

    fn prune(&self) {
        let mut idle = self.idle.lock();
        idle.retain(|entry| entry.since.elapsed() < POOL_LIFETIME);
    }

    /// Drop warm decoders whose source is no longer part of the project.
    pub fn retain_paths(&self, keep: &std::collections::HashSet<PathBuf>) {
        let mut idle = self.idle.lock();
        idle.retain(|entry| keep.contains(&entry.stream.spec().path));
    }

    /// Drop warm decoders for one deleted source.
    pub fn remove_path(&self, path: &Path) {
        let mut idle = self.idle.lock();
        idle.retain(|entry| entry.stream.spec().path != path);
    }
}

/// The editor's shared decoder pool.
pub fn decoder_pool() -> &'static DecoderPool {
    static POOL: LazyLock<DecoderPool> = LazyLock::new(DecoderPool::new);
    &POOL
}

impl DecoderPool {
    fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
        }
    }
}

/// Decode a single frame at `at` seconds, scaled into a `width`x`height` box.
pub fn extract_frame(
    path: &Path,
    at: f64,
    width: u32,
    height: u32,
    hw_accel: Option<&[String]>,
) -> Result<Vec<u8>> {
    let ffmpeg = ffmpeg()?;
    let filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black,format=bgra"
    );
    let mut cmd = app_cmd(&ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if let Some(accel) = hw_accel {
        cmd.args(accel);
    }
    cmd.arg("-ss")
        .arg(secs(at.max(0.0)))
        .arg("-i")
        .arg(path)
        .args(["-frames:v", "1", "-an", "-sn", "-dn", "-vf", &filter])
        .args(["-f", "rawvideo", "-pix_fmt", "bgra", "-"]);
    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to extract frame from {}", path.display()))?;
    let expected = (width as usize) * (height as usize) * 4;
    if output.stdout.len() < expected {
        bail!(
            "frame extraction returned {} of {} bytes for {}",
            output.stdout.len(),
            expected,
            path.display()
        );
    }
    let mut frame = output.stdout;
    frame.truncate(expected);
    Ok(frame)
}

/// Decode evenly spaced stills from a video in one FFmpeg process. The frames
/// are horizontally stacked, so callers can split the returned BGRA buffer into
/// individual timeline thumbnails without spawning one process per frame.
pub fn extract_filmstrip(
    path: &Path,
    duration: f64,
    count: u32,
    width: u32,
    height: u32,
    hw_accel: Option<&[String]>,
) -> Result<Vec<Vec<u8>>> {
    let count = count.clamp(1, 12);
    let ffmpeg = ffmpeg()?;
    let mut cmd = app_cmd(&ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    let span = duration.max(0.001);
    for index in 0..count {
        let at = span * (index as f64 + 0.5) / count as f64;
        if let Some(accel) = hw_accel {
            cmd.args(accel);
        }
        cmd.arg("-ss").arg(secs(at)).arg("-i").arg(path);
    }
    let mut filter = String::new();
    for index in 0..count {
        filter.push_str(&format!(
            "[{index}:v]scale={width}:{height}:force_original_aspect_ratio=decrease,\
             pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black,format=bgra[v{index}];"
        ));
        filter.push_str(&format!("[v{index}]"));
    }
    filter.push_str(&format!("hstack=inputs={count},format=bgra[out]"));
    cmd.args([
        "-filter_complex",
        &filter,
        "-map",
        "[out]",
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-dn",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "bgra",
        "pipe:1",
    ]);
    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to extract thumbnails from {}", path.display()))?;
    let frame_bytes = (width as usize) * (height as usize) * 4;
    let expected = frame_bytes * count as usize;
    if output.stdout.len() < expected {
        bail!(
            "thumbnail strip returned {} of {} bytes for {}",
            output.stdout.len(),
            expected,
            path.display()
        );
    }
    Ok(output.stdout[..expected]
        .chunks_exact(frame_bytes)
        .map(|frame| frame.to_vec())
        .collect())
}

/// Decode a sequence of small grayscale frames for motion tracking.
///
/// One FFmpeg process streams the whole clip at a reduced frame rate and size,
/// so tracking thousands of frames costs one seek instead of one process per
/// sample.
#[allow(clippy::too_many_arguments)]
pub fn extract_gray_frames(
    path: &Path,
    start: f64,
    duration: f64,
    fps: f32,
    width: u32,
    height: u32,
) -> Result<Vec<Vec<u8>>> {
    let ffmpeg = ffmpeg()?;
    let width = width.max(2) & !1;
    let height = height.max(2) & !1;
    let fps = fps.clamp(0.1, 60.0);
    let filter = format!(
        "fps={fps},scale={width}:{height}:force_original_aspect_ratio=decrease,\
         pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,format=gray"
    );
    let mut cmd = app_cmd(&ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"])
        .arg("-ss")
        .arg(secs(start.max(0.0)))
        .arg("-t")
        .arg(secs(duration.max(0.01)))
        .arg("-i")
        .arg(path)
        .args(["-an", "-sn", "-dn", "-vf", &filter])
        .args(["-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"]);
    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to decode tracking frames from {}", path.display()))?;
    let frame_bytes = (width as usize) * (height as usize);
    if output.stdout.len() < frame_bytes {
        bail!(
            "tracking decode returned {} bytes for {}",
            output.stdout.len(),
            path.display()
        );
    }
    Ok(output
        .stdout
        .chunks_exact(frame_bytes)
        .map(|frame| frame.to_vec())
        .collect())
}

/// Decode a slice of an audio stream as interleaved stereo f32 samples.
/// Decode `duration` seconds of source audio into `duration / speed` seconds of
/// output, pitch-corrected with FFmpeg's `atempo` filters.
pub fn decode_audio_speed(
    path: &Path,
    start: f64,
    duration: f64,
    sample_rate: u32,
    speed: f32,
) -> Result<Vec<f32>> {
    let ffmpeg = ffmpeg()?;
    let mut cmd = app_cmd(&ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"])
        .arg("-ss")
        .arg(secs(start.max(0.0)))
        .arg("-t")
        .arg(secs(duration.max(0.0)))
        .arg("-i")
        .arg(path)
        .args(["-vn", "-sn", "-dn"]);
    let speed = speed.clamp(0.25, 8.0);
    if (speed - 1.0).abs() > 1e-3 {
        let mut remaining = speed as f64;
        let mut filters: Vec<String> = Vec::new();
        while remaining > 2.0 {
            filters.push("atempo=2.0".to_string());
            remaining /= 2.0;
        }
        while remaining < 0.5 {
            filters.push("atempo=0.5".to_string());
            remaining /= 0.5;
        }
        filters.push(format!("atempo={remaining:.6}"));
        cmd.arg("-af").arg(filters.join(","));
    }
    cmd.arg("-ac")
        .arg("2")
        .arg("-ar")
        .arg(sample_rate.to_string())
        .args(["-f", "f32le", "-"]);
    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to decode audio from {}", path.display()))?;
    if !output.status.success() || output.stdout.is_empty() {
        bail!("audio decode produced no samples for {}", path.display());
    }
    let mut bytes = output.stdout;
    let usable = bytes.len() - (bytes.len() % 8);
    bytes.truncate(usable);
    let mut samples = Vec::with_capacity(usable / 4);
    for chunk in bytes.chunks_exact(4) {
        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Ok(samples)
}

pub fn probe_json(path: &Path) -> Result<Value> {
    let ffprobe = ffprobe()?;
    let out = run_capture(
        &ffprobe,
        &[
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            path.to_str()
                .ok_or_else(|| anyhow!("path is not valid UTF-8: {}", path.display()))?,
        ],
    )?;
    serde_json::from_str(&out).context("could not parse ffprobe output")
}

/// Write a stereo 16-bit PCM WAV file header and return the writer plus the
/// `data` size offset that has to be patched after streaming.
pub fn write_wav_header<W: Write>(writer: &mut W, sample_rate: u32) -> Result<()> {
    let channels: u16 = 2;
    let bits: u16 = 16;
    let byte_rate = sample_rate * channels as u32 * (bits / 8) as u32;
    writer.write_all(b"RIFF")?;
    writer.write_all(&0u32.to_le_bytes())?; // patched later
    writer.write_all(b"WAVE")?;
    writer.write_all(b"fmt ")?;
    writer.write_all(&16u32.to_le_bytes())?;
    writer.write_all(&1u16.to_le_bytes())?; // PCM
    writer.write_all(&channels.to_le_bytes())?;
    writer.write_all(&sample_rate.to_le_bytes())?;
    writer.write_all(&byte_rate.to_le_bytes())?;
    writer.write_all(&(channels * bits / 8).to_le_bytes())?;
    writer.write_all(&bits.to_le_bytes())?;
    writer.write_all(b"data")?;
    writer.write_all(&0u32.to_le_bytes())?; // patched later
    Ok(())
}

/// Min/max/RMS summary for a single waveform bin, stored as quantised i16 so
/// long timelines keep a small memory footprint.
#[derive(Clone, Copy, Default)]
pub struct WaveBin {
    pub min: i16,
    pub max: i16,
    pub rms: u16,
}

const WAVE_SCALE: f32 = i16::MAX as f32;

fn wave_sample(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * WAVE_SCALE) as i16
}

fn wave_rms(value: f32) -> u16 {
    (value.clamp(0.0, 1.0) * WAVE_SCALE) as u16
}

impl WaveBin {
    pub fn min_f32(self) -> f32 {
        self.min as f32 / WAVE_SCALE
    }

    pub fn max_f32(self) -> f32 {
        self.max as f32 / WAVE_SCALE
    }

    pub fn rms_f32(self) -> f32 {
        self.rms as f32 / WAVE_SCALE
    }
}

/// Stereo waveform envelope: fixed time per bin, one summary per channel.
pub struct Waveform {
    pub bin_secs: f64,
    /// True when the source actually had two different channels. Mono files
    /// are duplicated to stereo by FFmpeg, so plain `left != right` checks are
    /// not enough to tell the layouts apart.
    pub stereo: bool,
    pub left: Vec<WaveBin>,
    pub right: Vec<WaveBin>,
}

#[derive(Clone, Copy)]
struct BinAcc {
    min_l: f32,
    max_l: f32,
    min_r: f32,
    max_r: f32,
    sum_l: f64,
    sum_r: f64,
    count: f64,
}

impl BinAcc {
    fn empty() -> Self {
        Self {
            min_l: f32::INFINITY,
            max_l: f32::NEG_INFINITY,
            min_r: f32::INFINITY,
            max_r: f32::NEG_INFINITY,
            sum_l: 0.0,
            sum_r: 0.0,
            count: 0.0,
        }
    }

    fn wave(self) -> WaveBin {
        if self.count <= 0.0 {
            return WaveBin::default();
        }
        WaveBin {
            min: wave_sample(self.min_l),
            max: wave_sample(self.max_l),
            rms: wave_rms((self.sum_l / self.count).sqrt() as f32),
        }
    }

    fn wave_right(self) -> WaveBin {
        if self.count <= 0.0 {
            return WaveBin::default();
        }
        WaveBin {
            min: wave_sample(self.min_r),
            max: wave_sample(self.max_r),
            rms: wave_rms((self.sum_r / self.count).sqrt() as f32),
        }
    }
}

fn accumulate_wave_frame(
    frame: &[u8],
    frame_index: &mut u64,
    acc: &mut [BinAcc],
    samples_per_bin: f64,
    stereo: &mut bool,
) {
    let left = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
    let right = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
    if (left - right).abs() > 1e-5 {
        *stereo = true;
    }
    let bin = (*frame_index as f64 / samples_per_bin) as usize;
    if let Some(slot) = acc.get_mut(bin) {
        slot.min_l = slot.min_l.min(left);
        slot.max_l = slot.max_l.max(left);
        slot.min_r = slot.min_r.min(right);
        slot.max_r = slot.max_r.max(right);
        slot.sum_l += (left as f64) * (left as f64);
        slot.sum_r += (right as f64) * (right as f64);
        slot.count += 1.0;
    }
    *frame_index += 1;
}

/// Decode the audio track as stereo and reduce it to per-bin min/max/RMS
/// envelopes for waveform drawing. The decode is streamed, so even very long
/// files never sit in memory.
pub fn audio_waveform(
    path: &Path,
    duration: f64,
    sample_rate: u32,
    bin_seconds: f64,
) -> Result<Waveform> {
    if duration <= 0.0 || !duration.is_finite() || bin_seconds <= 0.0 {
        bail!("cannot compute peaks for an empty timeline");
    }
    let ffmpeg = ffmpeg()?;
    let bins = ((duration / bin_seconds).ceil() as usize).max(1);
    let mut cmd = app_cmd(&ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"])
        .arg("-i")
        .arg(path)
        .args(["-vn", "-sn", "-dn"])
        .arg("-ac")
        .arg("2")
        .arg("-ar")
        .arg(sample_rate.to_string())
        .args(["-f", "f32le", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().context("failed to start waveform decoder")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("waveform decoder produced no output"))?;
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut acc = vec![BinAcc::empty(); bins];
    let mut buf = [0u8; 32 * 1024];
    let mut carry = [0u8; 8];
    let mut carry_len = 0usize;
    let mut frame_index: u64 = 0;
    let mut stereo = false;
    let samples_per_bin = (sample_rate as f64 * bin_seconds).max(1.0);
    loop {
        let read = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err) => {
                let _ = child.kill();
                return Err(err).context("reading waveform decoder output");
            }
        };
        let mut offset = 0usize;
        if carry_len > 0 {
            let want = 8 - carry_len;
            let take = want.min(read);
            carry[carry_len..carry_len + take].copy_from_slice(&buf[..take]);
            carry_len += take;
            offset = take;
            if carry_len == 8 {
                accumulate_wave_frame(
                    &carry,
                    &mut frame_index,
                    &mut acc,
                    samples_per_bin,
                    &mut stereo,
                );
                carry_len = 0;
            } else {
                continue;
            }
        }
        let available = read - offset;
        let whole = available / 8;
        for frame in buf[offset..offset + whole * 8].chunks_exact(8) {
            accumulate_wave_frame(
                frame,
                &mut frame_index,
                &mut acc,
                samples_per_bin,
                &mut stereo,
            );
        }
        let leftover = available % 8;
        if leftover > 0 {
            let start = offset + whole * 8;
            carry[..leftover].copy_from_slice(&buf[start..start + leftover]);
            carry_len = leftover;
        }
    }
    let _ = child.wait();
    let mut left = Vec::with_capacity(bins);
    let mut right = Vec::with_capacity(bins);
    for slot in acc {
        left.push(slot.wave());
        right.push(slot.wave_right());
    }
    Ok(Waveform {
        bin_secs: bin_seconds,
        stereo,
        left,
        right,
    })
}

#[cfg(test)]
pub fn test_source(name: &str, seconds: u32, fps: u32) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("qdit-stream-tests");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{name}-{seconds}s-{fps}fps.mkv"));
    if path.is_file() {
        return Some(path);
    }
    let ffmpeg = ffmpeg().ok()?;
    let pattern = format!("testsrc2=size=160x96:rate={fps}:duration={seconds}");
    let status = app_cmd(&ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &pattern,
            "-c:v",
            "mpeg4",
            "-q:v",
            "2",
            "-g",
            &fps.to_string(),
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&path)
        .status()
        .ok()?;
    status.success().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    const WIDTH: u32 = 160;
    const HEIGHT: u32 = 96;
    const FPS: f32 = 25.0;

    fn spec(path: &Path) -> StreamSpec {
        StreamSpec::new(
            path,
            WIDTH,
            HEIGHT,
            "scale=160:96:flags=bilinear",
            FPS,
            None,
        )
    }

    /// Reference decoder: one process, frames read straight off the pipe, the
    /// way the renderer used to consume a stream.
    fn reference_frames(path: &Path, count: usize) -> Vec<Vec<u8>> {
        let ffmpeg = ffmpeg().unwrap();
        let spec = spec(path);
        let mut child = app_cmd(&ffmpeg)
            .args(["-hide_banner", "-nostdin", "-loglevel", "error"])
            .arg("-ss")
            .arg("0.000000")
            .arg("-i")
            .arg(&spec.path)
            .args(["-an", "-sn", "-dn", "-vf", &spec.filter()])
            .args(["-f", "rawvideo", "-pix_fmt", "bgra", "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let frame_bytes = (WIDTH * HEIGHT * 4) as usize;
        let mut frames = Vec::new();
        for _ in 0..count {
            let mut frame = vec![0u8; frame_bytes];
            if stdout.read_exact(&mut frame).is_err() {
                break;
            }
            frames.push(frame);
        }
        let _ = child.kill();
        let _ = child.wait();
        frames
    }

    fn time_at(index: usize) -> f64 {
        index as f64 / FPS as f64
    }

    #[test]
    fn streams_frames_in_order_like_a_plain_decoder() {
        let Some(path) = test_source("ordered", 3, 25) else {
            return;
        };
        let reference = reference_frames(&path, 40);
        assert_eq!(reference.len(), 40, "reference decoder produced no frames");
        let mut stream = VideoStream::open(spec(&path), 0.0).unwrap();
        for (index, expected) in reference.iter().enumerate() {
            let frame = stream
                .frame_at(time_at(index))
                .unwrap()
                .unwrap_or_else(|| panic!("no frame for index {index}"));
            assert_eq!(frame.as_slice(), expected.as_slice(), "frame {index}");
        }
        // Playback must recycle: two buffers are all a stream ever allocates.
        assert!(
            stream.buffers_allocated() <= STREAM_FRAMES,
            "stream allocated {} buffers",
            stream.buffers_allocated()
        );
    }

    #[test]
    fn repeat_requests_reuse_the_decoded_frame() {
        let Some(path) = test_source("repeat", 3, 25) else {
            return;
        };
        let mut stream = VideoStream::open(spec(&path), 0.0).unwrap();
        let first = stream.frame_at(6.0 / FPS as f64).unwrap().unwrap();
        let again = stream.frame_at(6.0 / FPS as f64).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &again), "repeat request re-decoded");
        // Also inside the half frame window the frame on screen is reused.
        let nearby = stream.frame_at(6.2 / FPS as f64).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &nearby));
    }

    #[test]
    fn backwards_and_far_forward_requests_land_on_the_right_frames() {
        let Some(path) = test_source("seeks", 4, 25) else {
            return;
        };
        let reference = reference_frames(&path, 90);
        let mut stream = VideoStream::open(spec(&path), time_at(20)).unwrap();
        // Forward playback.
        for (index, expected) in reference.iter().enumerate().take(30).skip(20) {
            let frame = stream.frame_at(time_at(index)).unwrap().unwrap();
            assert_eq!(frame.as_slice(), expected.as_slice(), "forward {index}");
        }
        // Backwards scrub: the decoder restarts at the target.
        for index in [5usize, 4, 29, 7] {
            let frame = stream.frame_at(time_at(index)).unwrap().unwrap();
            assert_eq!(
                frame.as_slice(),
                reference[index].as_slice(),
                "seek {index}"
            );
        }
        // A jump far ahead of the decode position is served by a seek too.
        let frame = stream.frame_at(time_at(80)).unwrap().unwrap();
        assert_eq!(frame.as_slice(), reference[80].as_slice(), "far forward");
        assert!(
            stream.buffers_allocated() <= STREAM_FRAMES,
            "seeking allocated {} buffers",
            stream.buffers_allocated()
        );
    }

    #[test]
    fn stream_holds_its_last_frame_at_the_end_of_the_source() {
        let Some(path) = test_source("end", 2, 25) else {
            return;
        };
        let last = 2 * 25 - 1;
        let reference = reference_frames(&path, last + 1);
        let mut stream = VideoStream::open(spec(&path), time_at(last)).unwrap();
        let frame = stream.frame_at(time_at(last)).unwrap().unwrap();
        assert_eq!(frame.as_slice(), reference[last].as_slice());
        // Asking past the end keeps the last frame instead of going black.
        for extra in 1..4 {
            let frame = stream
                .frame_at(time_at(last) + extra as f64 / FPS as f64)
                .unwrap();
            assert!(
                frame.is_some(),
                "picture vanished past the end of the source"
            );
        }
    }

    #[test]
    fn idle_stream_parking_resumes_where_it_was_asked() {
        let Some(path) = test_source("idle", 4, 25) else {
            return;
        };
        let reference = reference_frames(&path, 90);
        let mut stream = VideoStream::open(spec(&path), 0.0).unwrap();
        let frame = stream.frame_at(time_at(10)).unwrap().unwrap();
        assert_eq!(frame.as_slice(), reference[10].as_slice());
        drop(frame);
        // Long enough for the decoder thread to release its process and buffers.
        std::thread::sleep(IDLE_PARK + Duration::from_millis(400));
        // A parked stream owns no memory at all: the process is gone, the
        // buffers are freed and the frame that was on screen is released.
        let mut waited = 0;
        while stream.buffers_allocated() > 0 && waited < 100 {
            std::thread::sleep(Duration::from_millis(10));
            waited += 1;
        }
        assert_eq!(
            stream.buffers_allocated(),
            0,
            "an idle stream must not keep frame buffers"
        );
        let frame = stream.frame_at(time_at(11)).unwrap().unwrap();
        assert_eq!(
            frame.as_slice(),
            reference[11].as_slice(),
            "resumed stream decoded the wrong frame"
        );
    }

    /// Render a tiny animated GIF and a still PNG next to the test clips.
    fn test_gif(name: &str) -> Option<PathBuf> {
        let dir = std::env::temp_dir().join("qdit-stream-tests");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("{name}.gif"));
        if path.is_file() {
            return Some(path);
        }
        let ffmpeg = ffmpeg().ok()?;
        let status = app_cmd(&ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x48:rate=10:duration=0.8",
                "-vf",
                "fps=10",
            ])
            .arg(&path)
            .status()
            .ok()?;
        status.success().then_some(path)
    }

    fn test_png(name: &str) -> Option<PathBuf> {
        let dir = std::env::temp_dir().join("qdit-stream-tests");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("{name}.png"));
        if path.is_file() {
            return Some(path);
        }
        let ffmpeg = ffmpeg().ok()?;
        let status = app_cmd(&ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x336699:s=64x48",
                "-frames:v",
                "1",
            ])
            .arg(&path)
            .status()
            .ok()?;
        status.success().then_some(path)
    }

    #[test]
    fn animated_gifs_are_treated_as_video_and_stills_stay_stills() {
        // A GIF that only ever shows its first frame cannot be looped or
        // animated on the timeline, so animated ones decode like video.
        let Some(gif) = test_gif("animated") else {
            return;
        };
        let gif_media = crate::media::probe(&gif).unwrap();
        assert_eq!(gif_media.kind, crate::media::MediaKind::Video);
        assert!(gif_media.has_video);
        assert!(gif_media.duration > 0.3, "duration {}", gif_media.duration);
        // A still PNG keeps the cheap still-image path.
        let Some(png) = test_png("still") else {
            return;
        };
        let png_media = crate::media::probe(&png).unwrap();
        assert_eq!(png_media.kind, crate::media::MediaKind::Image);
    }

    #[test]
    fn hardware_fallback_reuses_the_software_spec() {
        let Some(path) = test_source("hw", 2, 25) else {
            return;
        };
        let hw = vec!["-hwaccel".to_string(), "nonexistent".to_string()];
        let spec = StreamSpec::new(
            &path,
            WIDTH,
            HEIGHT,
            "scale=160:96:flags=bilinear",
            FPS,
            Some(&hw),
        );
        let software = spec.without_hardware();
        assert_eq!(software.width, spec.width);
        assert!(software.hw.is_empty());
        let mut stream = VideoStream::open(software, 0.0).unwrap();
        assert!(stream.frame_at(0.0).unwrap().is_some());
    }
}
