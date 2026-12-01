//! Wires a `FrameSource` and an `Encoder` together into a running pipeline:
//! one thread captures, one thread converts + encodes, and encoded frames
//! come out through a bounded channel. No network/transport here (that is
//! slice 1.2b) -- this just proves the video path end to end.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::capture::{FrameSource, RawFrame};
use crate::encode::{EncodedFrame, Encoder, RateTarget};

/// How many encoded frames may sit in the output channel before new ones get
/// dropped. Keeps memory/latency bounded when nothing is draining the
/// channel yet (no transport in this slice).
const FRAME_CHANNEL_CAPACITY: usize = 4;

/// How long the encode thread waits on the condvar between polls of the
/// stop flag, so `stop()` doesn't have to wait for a whole frame interval.
const SLOT_WAIT_TIMEOUT: Duration = Duration::from_millis(100);

/// How often the encode thread re-encodes the last captured frame as a cheap
/// P-frame while the source is quiet and no keyframe is requested. libwebrtc
/// asks for a keyframe (PLI) after ~3 s without a decodable frame; an
/// unchanged-image P-frame once a second keeps the receiver's buffer fed, so
/// a static screen causes neither PLI nor a (large) IDR in response.
///
/// This is the steady-state pulse. Right after real content the encode
/// thread runs a faster "refine burst" instead (see `REFINE_MAX_REPEATS`),
/// and falls back to this interval once the burst is over.
const IDLE_REPEAT_INTERVAL: Duration = Duration::from_secs(1);

/// Cap on back-to-back "refine" repeats of the last frame after real
/// content, while the source is quiet. A rate-controlled encoder (measured:
/// Media Foundation software H.264, CBR 6 Mbit/s, 1080p) lowers QP by at most
/// 2 per frame, so after a scroll (QP 36) a frozen screen needs ~10
/// re-encodes to reach clean text (QP 16). With only the 1 s idle pulse that
/// is ~12 s of blurry text; repeating at the poll rate (`SLOT_WAIT_TIMEOUT`,
/// <= 10 fps) converges in well under a second. 15 leaves headroom over 10.
const REFINE_MAX_REPEATS: u32 = 15;

/// An encoded refine repeat smaller than this means the encoder has
/// converged (the unchanged picture costs ~1 kB at final QP): nothing is
/// left to refine, so the burst ends early.
const REFINE_DONE_BYTES: usize = 2048;

/// Burst capacity of the fps pacer's token bucket (see the encode thread in
/// `Pipeline::start`): how many frames may pass back to back after a stall
/// before the target fps applies again. Three is enough to absorb a
/// catch-up burst from a source that oversleeps by a couple of intervals,
/// small enough not to matter for the rate the encoder sees.
const PACER_BURST: f64 = 3.0;

/// Token-bucket fps pacer for the encode thread: tokens accrue at the
/// target fps along the *capture* clock (`RawFrame::ts`), one token per
/// encoded frame, capped at `PACER_BURST`. The cap is what lets a source
/// that stalled and then caught up in a burst (the synthetic source on a
/// loaded CI VM, see slice 2.1d; a real capture after a hiccup) still
/// deliver the frames it "owes" instead of losing them, while steady-state
/// throughput stays capped at the target fps. Starts full so the first
/// frames go straight through. Pure (time is the frame's own timestamp), so
/// it is unit-tested with synthetic instants rather than by racing real
/// threads against the wall clock.
struct Pacer {
    tokens: f64,
    last_ts: Option<Instant>,
}

impl Pacer {
    fn new() -> Self {
        Self {
            tokens: PACER_BURST,
            last_ts: None,
        }
    }

    /// Whether a frame captured at `ts` should be encoded at `fps`: tops
    /// the bucket up by the capture-clock time since the previous frame,
    /// then spends one token if there is one.
    fn admit(&mut self, ts: Instant, fps: u32) -> bool {
        let fps = fps.max(1);
        if let Some(last) = self.last_ts {
            let elapsed = ts.saturating_duration_since(last).as_secs_f64();
            self.tokens = (self.tokens + elapsed * f64::from(fps)).min(PACER_BURST);
        }
        self.last_ts = Some(ts);
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[derive(Debug, Default)]
pub struct PipelineStats {
    pub captured: AtomicU64,
    pub encoded: AtomicU64,
    pub dropped: AtomicU64,
    pub keyframes: AtomicU64,
    /// Raw frames skipped by the fps pacer (see `RateControl`/`Pipeline`'s
    /// encode loop) before they ever reached the encoder -- distinct from
    /// `dropped`, which counts frames the encoder produced but the output
    /// channel couldn't take.
    pub paced_out: AtomicU64,
    /// Captured frames the encode thread never took because the capture
    /// thread replaced them in the slot first -- i.e. frames arrived faster
    /// than the encoder consumed them. Distinct from `paced_out` (skipped on
    /// purpose, cheaply) and `dropped` (encoded but not delivered).
    /// Diagnostic only: a source faster than the encoder overwrites frames
    /// the pacer would have skipped anyway; the adaptation controller reads
    /// `overruns` instead.
    pub overwritten: AtomicU64,
    /// The subset of `overwritten` where the encode thread had not taken a
    /// frame from the slot for at least one target frame interval (see
    /// `is_overrun`) -- the honest "encoder can't keep up with the target
    /// fps" signal `crate::adapt` steps fps down on.
    pub overruns: AtomicU64,
    /// Keyframes produced by re-encoding the last captured frame after a
    /// `SLOT_WAIT_TIMEOUT` wait found no new frame in the slot and a
    /// keyframe request was pending (see the encode thread in
    /// `Pipeline::start_with_keyframe_flag`) -- the fix for a client joining
    /// a session where nothing on screen has changed since: without this,
    /// there is nothing to encode a keyframe from until the screen next
    /// changes. Included in `keyframes` too; this counts the subset that
    /// came from a repeat rather than a freshly captured frame.
    pub keyframe_repeats: AtomicU64,
    /// Non-key frames produced by re-encoding the last captured frame while
    /// the source was quiet (see `IDLE_REPEAT_INTERVAL`), so the receiver
    /// never starves into a PLI on a static screen.
    pub idle_repeats: AtomicU64,
    /// Sum of wall-clock time spent inside `Encoder::encode` for every call that returned
    /// `Ok(Some(_))`, in microseconds -- read as a delta per window together with `encoded`
    /// to get an average (see `signaling::StatsWindow`).
    pub encode_us_total: AtomicU64,
    /// Longest single `Encoder::encode` call seen since the last reader reset it with
    /// `swap(0)` (`StatsWindow` does, once per summary window).
    pub encode_us_max: AtomicU64,
}

/// Runtime bitrate/fps target shared between whoever drives adaptation
/// (slice 2.3's controller, or a test) and the pipeline's encode thread:
/// `set()` stages a `RateTarget` for the encode thread to pick up and apply
/// on its next iteration (`encoder.set_rate`), and records the fps so the
/// encode thread's pacer can budget capture-to-encode at that rate without
/// waiting for the encoder to actually apply it.
#[derive(Debug, Default)]
pub struct RateControl {
    pending: Mutex<Option<RateTarget>>,
    /// Staged preset QP ceiling: outer `Some` = a change is waiting to be
    /// applied, inner value is what to apply (`None` = no preset cap).
    pending_max_qp: Mutex<Option<Option<u8>>>,
    fps: Arc<AtomicU32>,
}

impl RateControl {
    fn new(initial: RateTarget) -> Self {
        Self {
            pending: Mutex::new(None),
            pending_max_qp: Mutex::new(None),
            fps: Arc::new(AtomicU32::new(initial.fps)),
        }
    }

    /// Stages `target` for the encode thread to apply, and updates the fps
    /// the pacer uses immediately (it doesn't need to wait for the encoder
    /// to actually pick up the new rate).
    pub fn set(&self, target: RateTarget) {
        *self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(target);
        self.fps.store(target.fps, Ordering::Release);
    }

    /// Stages a preset QP ceiling (`None` = no preset cap) for the encode
    /// thread to apply via `Encoder::set_max_qp` before its next frame.
    pub fn set_max_qp(&self, max_qp: Option<u8>) {
        *self
            .pending_max_qp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(max_qp);
    }

    /// The fps the pacer is currently budgeting frames at.
    pub fn fps(&self) -> u32 {
        self.fps.load(Ordering::Acquire)
    }
}

/// Single-slot mailbox from the capture thread to the encode thread: only
/// the most recent unconsumed frame is kept, older ones are overwritten.
struct FrameSlot {
    state: Mutex<SlotState>,
    condvar: Condvar,
}

#[derive(Default)]
struct SlotState {
    frame: Option<RawFrame>,
    /// Since when the encode thread has been busy with a frame (taken from
    /// the slot, or an idle/keyframe repeat); `None` while it waits on the
    /// slot. The capture thread compares it with the target frame interval
    /// on every overwrite (`is_overrun`).
    busy_since: Option<Instant>,
}

/// Whether overwriting a not-yet-taken frame at `now` means the encode
/// thread can't keep up with `fps`: only if it has been busy with one frame
/// for a whole target frame interval. A capture source faster than the encoder
/// (WGC at the monitor's refresh rate) overwrites frames during every
/// encode, but while one encode is shorter than the frame interval those
/// frames would have been skipped by the pacer anyway. Windows host 0.2.0
/// live log (2026-10-23, 2560x1440, NVIDIA MFT, ~28 ms per frame): 3.3
/// overwrites per 5 s at a 125 ms budget (8 fps) kept fps pinned at 8-15
/// and flapping 10 <-> 30 (724 `reason="encoder"` decisions in 3 h).
fn is_overrun(busy_since: Option<Instant>, now: Instant, fps: u32) -> bool {
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    busy_since.is_some_and(|at| now.saturating_duration_since(at) >= interval)
}

pub struct PipelineHandle {
    pub frames: mpsc::Receiver<EncodedFrame>,
    request_keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Stop flag of the frame source itself (`FrameSource::stop_signal`), raised
    /// by `stop()` so a source blocked on a static screen wakes up.
    source_stop: Option<Arc<AtomicBool>>,
    pub stats: Arc<PipelineStats>,
    rate_control: Arc<RateControl>,
    capture_thread: Option<JoinHandle<()>>,
    encode_thread: Option<JoinHandle<()>>,
    /// Raises the Windows timer resolution while the pipeline lives (V-3).
    _timer: crate::platform::timer_resolution::Guard,
}

pub struct Pipeline;

impl Pipeline {
    pub fn start(
        source: Box<dyn FrameSource>,
        encoder: Box<dyn Encoder>,
        initial: RateTarget,
    ) -> PipelineHandle {
        Self::start_with_keyframe_flag(source, encoder, initial, Arc::new(AtomicBool::new(false)))
    }

    /// Same as `start`, but takes the keyframe-request flag instead of
    /// creating a fresh one. The flag is shared across every pipeline in a
    /// session: the transport's PLI/FIR handler (`PeerSession::start_video`)
    /// holds one `Arc` for the whole session, while the pipeline itself gets
    /// torn down and rebuilt whenever the transmitted display changes
    /// (slice 2.4) -- rebuilding it would lose a keyframe request that
    /// arrived mid-switch.
    pub fn start_with_keyframe_flag(
        mut source: Box<dyn FrameSource>,
        mut encoder: Box<dyn Encoder>,
        initial: RateTarget,
        request_keyframe: Arc<AtomicBool>,
    ) -> PipelineHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let source_stop = source.stop_signal();
        let stats = Arc::new(PipelineStats::default());
        let rate_control = Arc::new(RateControl::new(initial));
        let slot = Arc::new(FrameSlot {
            state: Mutex::new(SlotState::default()),
            condvar: Condvar::new(),
        });
        let (tx, rx) = mpsc::channel(FRAME_CHANNEL_CAPACITY);
        source.follow_fps(Arc::clone(&rate_control.fps));

        let capture_thread = {
            let stop = Arc::clone(&stop);
            let slot = Arc::clone(&slot);
            let stats = Arc::clone(&stats);
            let rate_control = Arc::clone(&rate_control);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match source.next_frame() {
                        Ok(frame) => {
                            stats.captured.fetch_add(1, Ordering::Relaxed);
                            // Poisoning would mean the encode thread panicked
                            // while holding the lock; there's nothing sound
                            // to recover into, so surface the panic instead
                            // of masking it.
                            let mut guard = slot.state.lock().expect("frame slot mutex poisoned");
                            if guard.frame.replace(frame).is_some() {
                                // The encode thread never took the previous
                                // frame: it is still busy encoding the one
                                // before. Only an overwrite after a whole
                                // target frame interval is the "encoder
                                // can't keep up" signal the adaptation
                                // controller reads (see `is_overrun`).
                                stats.overwritten.fetch_add(1, Ordering::Relaxed);
                                if is_overrun(guard.busy_since, Instant::now(), rate_control.fps())
                                {
                                    stats.overruns.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            slot.condvar.notify_one();
                        }
                        Err(err) => {
                            // A live source returns `Err` after `stop_capture`
                            // from `Drop` -- that is the orderly stop (see
                            // `PipelineHandle::stop`), not a failure.
                            if !stop.load(Ordering::Relaxed) {
                                tracing::error!(
                                    error = %err,
                                    "capture source failed, stopping video pipeline"
                                );
                                stop.store(true, Ordering::Release);
                                slot.condvar.notify_all();
                            }
                            break;
                        }
                    }
                }
            })
        };

        let encode_thread = {
            let stop = Arc::clone(&stop);
            let slot = Arc::clone(&slot);
            let stats = Arc::clone(&stats);
            let request_keyframe = Arc::clone(&request_keyframe);
            let rate_control = Arc::clone(&rate_control);
            std::thread::spawn(move || {
                let mut pacer = Pacer::new();
                // The last frame actually handed to the encoder, kept
                // *without* cloning: `encoder.encode(&raw, ..)` below only
                // borrows it, so after the call the frame is still ours to
                // hold onto. Used to answer a keyframe request when the
                // source has gone quiet (see the `SlotWait::Timeout` arm
                // below) -- otherwise a client that joins a session with a
                // static screen never gets a first frame to decode.
                let mut last_raw: Option<RawFrame> = None;
                // When an encoded frame (of any kind) was last handed to the
                // output channel; drives the idle P-frame pulse.
                let mut last_sent = Instant::now();
                // Remaining "refine burst" repeats after real content (see
                // `REFINE_MAX_REPEATS`); while > 0 the `Timeout` arm
                // re-encodes the last frame every poll instead of waiting
                // for `IDLE_REPEAT_INTERVAL`.
                let mut refine_left: u32 = 0;

                // What the wait for the next slot frame ended with:
                // distinguishing a real timeout from a frame arriving lets
                // the loop below answer a pending keyframe request from
                // `last_raw` only when the source truly produced nothing in
                // time, not on every spurious condvar wakeup.
                enum SlotWait {
                    Frame(RawFrame),
                    Timeout,
                    Stopped,
                }

                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }

                    let outcome = {
                        let mut guard = slot.state.lock().expect("frame slot mutex poisoned");
                        guard.busy_since = None;
                        loop {
                            if let Some(frame) = guard.frame.take() {
                                guard.busy_since = Some(Instant::now());
                                break SlotWait::Frame(frame);
                            }
                            if stop.load(Ordering::Relaxed) {
                                break SlotWait::Stopped;
                            }
                            let (next_guard, timeout) = slot
                                .condvar
                                .wait_timeout(guard, SLOT_WAIT_TIMEOUT)
                                .expect("frame slot mutex poisoned");
                            guard = next_guard;
                            if timeout.timed_out() {
                                // The notify and the timeout can race; if a
                                // frame is there after all, prefer it.
                                if let Some(frame) = guard.frame.take() {
                                    guard.busy_since = Some(Instant::now());
                                    break SlotWait::Frame(frame);
                                }
                                break SlotWait::Timeout;
                            }
                            // Spurious wakeup with no frame yet: loop back
                            // and wait out the rest of the timeout.
                        }
                    };

                    let raw = match outcome {
                        SlotWait::Frame(frame) => frame,
                        SlotWait::Stopped => continue,
                        SlotWait::Timeout => {
                            // Nothing new arrived within `SLOT_WAIT_TIMEOUT`
                            // -- the source is quiet (a static screen: GDI's
                            // `frame_unchanged`, ScreenCaptureKit's own
                            // change-only delivery). If a keyframe is
                            // pending and there is something to encode, redo
                            // the last frame as one instead of waiting
                            // forever for the screen to change. At most once
                            // per timeout by construction (this arm runs at
                            // most once per `SLOT_WAIT_TIMEOUT`), and only
                            // when the encoder can actually take another
                            // frame -- never queue this behind a full
                            // channel.
                            if let Some(last) = last_raw.as_mut().filter(|_| tx.capacity() > 0) {
                                let force_keyframe = request_keyframe.swap(false, Ordering::AcqRel);
                                // No request, two regimes: right after real
                                // content a refine burst re-encodes the last
                                // frame on every poll (<= 10 fps) so the
                                // encoder's QP can settle; once it is over
                                // (or converged), a cheap P-frame pulse once
                                // the channel has been silent for a whole
                                // `IDLE_REPEAT_INTERVAL`.
                                let idle_pulse = !force_keyframe
                                    && (refine_left > 0
                                        || last_sent.elapsed() >= IDLE_REPEAT_INTERVAL);
                                if force_keyframe || idle_pulse {
                                    slot.state
                                        .lock()
                                        .expect("frame slot mutex poisoned")
                                        .busy_since = Some(Instant::now());
                                    last.set_ts(Instant::now());
                                    let started = Instant::now();
                                    match encoder.encode(last, force_keyframe) {
                                        Ok(Some(encoded)) => {
                                            let us = started.elapsed().as_micros() as u64;
                                            stats.encode_us_total.fetch_add(us, Ordering::Relaxed);
                                            stats.encode_us_max.fetch_max(us, Ordering::Relaxed);
                                            stats.encoded.fetch_add(1, Ordering::Relaxed);
                                            if force_keyframe {
                                                stats.keyframes.fetch_add(1, Ordering::Relaxed);
                                                stats
                                                    .keyframe_repeats
                                                    .fetch_add(1, Ordering::Relaxed);
                                                tracing::debug!(
                                                    "keyframe repeat: no new frame within \
                                                     timeout, re-encoded the last frame"
                                                );
                                            } else {
                                                if encoded.keyframe {
                                                    stats.keyframes.fetch_add(1, Ordering::Relaxed);
                                                }
                                                stats.idle_repeats.fetch_add(1, Ordering::Relaxed);
                                                if refine_left > 0 {
                                                    refine_left -= 1;
                                                    if encoded.data.len() < REFINE_DONE_BYTES {
                                                        refine_left = 0;
                                                    }
                                                }
                                                tracing::trace!(
                                                    "idle repeat: re-encoded the last frame to \
                                                     keep the receiver fed"
                                                );
                                            }
                                            last_sent = Instant::now();
                                            if tx.try_send(encoded).is_err() {
                                                stats.dropped.fetch_add(1, Ordering::Relaxed);
                                                request_keyframe.store(true, Ordering::Release);
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(err) => {
                                            tracing::error!(
                                                error = %err,
                                                "encoder failed, stopping video pipeline"
                                            );
                                            stop.store(true, Ordering::Release);
                                            break;
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                    };
                    let captured_at = raw.ts();

                    // (a) Apply any pending rate-control target before this
                    // frame, whether or not pacing ends up encoding it.
                    let pending = rate_control
                        .pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take();
                    if let Some(target) = pending {
                        if let Err(err) = encoder.set_rate(target) {
                            tracing::warn!(
                                error = %err,
                                bitrate_kbps = target.bitrate_kbps,
                                fps = target.fps,
                                "failed to apply rate target, continuing at previous rate"
                            );
                        }
                    }

                    let pending_max_qp = rate_control
                        .pending_max_qp
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take();
                    if let Some(max_qp) = pending_max_qp {
                        if let Err(err) = encoder.set_max_qp(max_qp) {
                            tracing::warn!(
                                error = %err,
                                max_qp = ?max_qp,
                                "failed to apply qp ceiling, continuing with previous one"
                            );
                        }
                    }

                    // (b) Pace to the target fps (see `Pacer`).
                    if !pacer.admit(captured_at, rate_control.fps()) {
                        stats.paced_out.fetch_add(1, Ordering::Relaxed);
                        // Still the most recent real frame the source
                        // produced, even though it isn't being encoded now
                        // -- keep it as the keyframe-repeat candidate.
                        // It is also a picture the encoder has not seen yet,
                        // so the refine repeat must encode it.
                        refine_left = REFINE_MAX_REPEATS;
                        last_raw = Some(raw);
                        continue;
                    }

                    // Never encode a frame nobody can take: dropping an
                    // already encoded P-frame would break the decoder's
                    // reference chain until the next keyframe. Skip the raw
                    // frame instead.
                    if tx.capacity() == 0 {
                        stats.dropped.fetch_add(1, Ordering::Relaxed);
                        // Same as the paced-out path: the newest picture is
                        // still unencoded, the refine repeat will take it.
                        refine_left = REFINE_MAX_REPEATS;
                        last_raw = Some(raw);
                        continue;
                    }

                    let force_keyframe = request_keyframe.swap(false, Ordering::AcqRel);

                    let started = Instant::now();
                    match encoder.encode(&raw, force_keyframe) {
                        Ok(Some(encoded)) => {
                            let us = started.elapsed().as_micros() as u64;
                            stats.encode_us_total.fetch_add(us, Ordering::Relaxed);
                            stats.encode_us_max.fetch_max(us, Ordering::Relaxed);
                            stats.encoded.fetch_add(1, Ordering::Relaxed);
                            if encoded.keyframe {
                                stats.keyframes.fetch_add(1, Ordering::Relaxed);
                            }
                            last_sent = Instant::now();
                            // Real content just went out: refine it while
                            // the source stays quiet.
                            refine_left = REFINE_MAX_REPEATS;
                            tracing::trace!(
                                convert_encode_latency_us =
                                    (encoded.ts - captured_at).as_micros() as u64,
                                keyframe = encoded.keyframe,
                                "encoded frame"
                            );
                            if tx.try_send(encoded).is_err() {
                                // Channel closed (receiver gone) or a race
                                // with the capacity check: the stream is now
                                // missing a reference frame, so recover with
                                // a keyframe.
                                stats.dropped.fetch_add(1, Ordering::Relaxed);
                                request_keyframe.store(true, Ordering::Release);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::error!(
                                error = %err,
                                "encoder failed, stopping video pipeline"
                            );
                            stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                    // The encoder only borrowed `raw`; it's still ours to
                    // keep as the keyframe-repeat candidate for the next
                    // time the source goes quiet.
                    last_raw = Some(raw);
                }
            })
        };

        PipelineHandle {
            frames: rx,
            request_keyframe,
            stop,
            source_stop,
            stats,
            rate_control,
            capture_thread: Some(capture_thread),
            encode_thread: Some(encode_thread),
            _timer: crate::platform::timer_resolution::high_resolution(),
        }
    }
}

impl PipelineHandle {
    /// Asks the encoder to produce a keyframe on the next encoded frame.
    pub fn request_keyframe(&self) {
        self.request_keyframe.store(true, Ordering::Release);
    }

    /// Shares the underlying keyframe-request flag so a transport layer
    /// (e.g. a PLI/FIR handler on the WebRTC video track) can set it
    /// directly, the same way `request_keyframe()` does.
    pub fn keyframe_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.request_keyframe)
    }

    /// Shares the rate-control handle a caller (the slice 2.3 adaptation
    /// controller, or a test) uses to push new bitrate/fps targets into the
    /// running encoder via `RateControl::set`.
    pub fn rate_control(&self) -> Arc<RateControl> {
        Arc::clone(&self.rate_control)
    }

    /// Stops both threads and waits for them to finish.
    ///
    /// For the synthetic source this returns promptly (it sleeps in bounded
    /// slices). Live sources (scap, GDI) expose `FrameSource::stop_signal`;
    /// `stop()` raises it and they return `Stopped` within `RECV_TIMEOUT`
    /// (scap) or one pacer tick (GDI), even on a static screen. Live capture
    /// shutdown itself is exercised manually, not by the test suite.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(signal) = &self.source_stop {
            signal.store(true, Ordering::Release);
        }
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.encode_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PipelineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::synthetic::SyntheticSource;
    use crate::encode::{build_encoder, EncoderConfig, EncoderKind};
    use std::time::Instant;
    use tokio::sync::mpsc::error::TryRecvError;

    /// The three pipeline tests below each spin up a capture thread and an
    /// encoder; run concurrently on a small CI VM (`macos-latest`, 3 vCPU)
    /// they starve each other and the wall-clock frame counts they assert
    /// on come out short (15 frames/s from a 30 fps source, a 60 fps source
    /// managing 25). Serialize them; the pacer's own logic is covered by the
    /// deterministic `pacer_*` tests, which don't need this.
    static PIPELINE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn serialized() -> std::sync::MutexGuard<'static, ()> {
        PIPELINE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn pacer_passes_a_steady_source_at_target_fps() {
        let base = Instant::now();
        let mut pacer = Pacer::new();
        // 30 fps source with ±3 ms capture jitter, target 30: every frame
        // must pass -- the bucket absorbs the jitter.
        let jitter = [0i64, 3, -2, 1, -3, 2, 0, -1, 3, -2];
        let mut admitted = 0;
        for i in 0..60u64 {
            let ts = base
                + Duration::from_micros(
                    (i as i64 * 33_333 + jitter[i as usize % jitter.len()] * 1000) as u64,
                );
            if pacer.admit(ts, 30) {
                admitted += 1;
            }
        }
        assert_eq!(admitted, 60);
    }

    #[test]
    fn pacer_caps_a_fast_source_at_target_fps() {
        let base = Instant::now();
        let mut pacer = Pacer::new();
        // 60 fps source, target 10, over 2 s: 20 frames' worth of tokens
        // plus the initial burst of 3.
        let admitted = (0..120u64)
            .filter(|&i| pacer.admit(at(base, i * 1000 / 60), 10))
            .count();
        // ±1 for the integer-millisecond timestamps (the last frame lands
        // at 1983 ms, not 2000).
        let expected = 20 + PACER_BURST as usize;
        assert!(
            (expected - 1..=expected).contains(&admitted),
            "expected ~{expected} admitted frames, got {admitted}"
        );
    }

    #[test]
    fn pacer_lets_a_catch_up_burst_through_after_a_stall() {
        let base = Instant::now();
        let mut pacer = Pacer::new();
        // Drain the initial burst with a steady 30 fps run.
        for i in 0..30u64 {
            assert!(pacer.admit(at(base, i * 1000 / 30), 30));
        }
        // 200 ms stall, then three frames 1 ms apart (a source catching up
        // on its schedule): all three pass on the tokens accrued during the
        // stall; the fourth, 1 ms later, doesn't.
        let stall_end = at(base, 1000 + 200);
        assert!(pacer.admit(stall_end, 30));
        assert!(pacer.admit(stall_end + Duration::from_millis(1), 30));
        assert!(pacer.admit(stall_end + Duration::from_millis(2), 30));
        assert!(!pacer.admit(stall_end + Duration::from_millis(3), 30));
    }

    #[test]
    fn pacer_follows_fps_changes_immediately() {
        let base = Instant::now();
        let mut pacer = Pacer::new();
        for i in 0..30u64 {
            assert!(pacer.admit(at(base, i * 1000 / 30), 30));
        }
        // Same 30 fps source, target dropped to 15: half the frames pass
        // (+1 for the fraction of a token left over from the 30 fps run).
        let admitted = (30..90u64)
            .filter(|&i| pacer.admit(at(base, i * 1000 / 30), 15))
            .count();
        assert!(
            (30..=31).contains(&admitted),
            "expected ~30 of 60 frames admitted at 15 fps, got {admitted}"
        );
    }

    fn drain_for(handle: &mut PipelineHandle, duration: Duration) -> Vec<EncodedFrame> {
        let deadline = Instant::now() + duration;
        let mut out = Vec::new();
        while Instant::now() < deadline {
            match handle.frames.try_recv() {
                Ok(frame) => out.push(frame),
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
                Err(TryRecvError::Disconnected) => break,
            }
        }
        out
    }

    /// Collects frames until `done(&frames)` holds or `timeout` passes --
    /// for tests that only need "enough frames eventually", not a rate, so a
    /// slow CI runner doesn't fail them.
    fn drain_until(
        handle: &mut PipelineHandle,
        timeout: Duration,
        done: impl Fn(&[EncodedFrame]) -> bool,
    ) -> Vec<EncodedFrame> {
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        while Instant::now() < deadline && !done(&out) {
            match handle.frames.try_recv() {
                Ok(frame) => out.push(frame),
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
                Err(TryRecvError::Disconnected) => break,
            }
        }
        out
    }

    #[test]
    fn synthetic_pipeline_produces_frames_and_honours_keyframe_requests() {
        let _guard = serialized();
        let source: Box<dyn FrameSource> = Box::new(SyntheticSource::new(64, 64, 30));
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");

        let mut handle = Pipeline::start(
            source,
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );

        // No rate check here: a busy 3-vCPU CI VM (`macos-latest`) has
        // delivered 18, then 11, then 8 frames in one second (slices 2.4,
        // 4.1). The exact pacing is covered by the deterministic `pacer_*`
        // tests; this one only proves the path runs, so it waits up to 5 s
        // for 12 frames.
        let received = drain_until(&mut handle, Duration::from_secs(5), |f| f.len() >= 12);
        assert!(
            received.len() >= 12,
            "expected >= 12 frames within 5s, got {}",
            received.len()
        );
        assert!(
            received[0].keyframe,
            "first encoded frame must be a keyframe"
        );

        handle.request_keyframe();
        let more = drain_until(&mut handle, Duration::from_secs(2), |f| {
            f.iter().any(|frame| frame.keyframe)
        });
        assert!(
            more.iter().any(|f| f.keyframe),
            "expected a keyframe shortly after request_keyframe()"
        );

        handle.stop();
    }

    #[test]
    fn pacing_caps_encoded_fps() {
        let _guard = serialized();
        let source: Box<dyn FrameSource> = Box::new(SyntheticSource::new(64, 64, 60));
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 10,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");

        let mut handle = Pipeline::start(
            source,
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 10,
            },
        );

        let received = drain_for(&mut handle, Duration::from_secs(2));
        let paced_out = handle.stats.paced_out.load(Ordering::Relaxed);
        let captured = handle.stats.captured.load(Ordering::Relaxed);
        handle.stop();

        // Wall-clock bounds only in the direction a slow machine can't
        // break: at most 10 fps * ~2 s plus the pacer's burst (the exact
        // rate is covered by `pacer_caps_a_fast_source_at_target_fps`), and
        // the pacer must have skipped something, however few frames the
        // 60 fps source actually managed.
        assert!(
            received.len() <= 26,
            "expected at most ~10 fps over 2 s, got {} frames",
            received.len()
        );
        assert!(
            paced_out >= 1,
            "expected the pacer to skip frames of a 60fps source \
             (captured={captured}, encoded={}), got paced_out=0",
            received.len()
        );
    }

    /// Wraps a synthetic source and records the fps hint it is handed.
    struct HintSource {
        inner: SyntheticSource,
        hint: Arc<Mutex<Option<Arc<AtomicU32>>>>,
    }

    impl FrameSource for HintSource {
        fn next_frame(&mut self) -> Result<RawFrame, crate::capture::CaptureError> {
            self.inner.next_frame()
        }
        fn size(&self) -> (u32, u32) {
            self.inner.size()
        }
        fn follow_fps(&mut self, fps: Arc<AtomicU32>) {
            *self.hint.lock().unwrap() = Some(fps);
        }
    }

    #[test]
    fn source_receives_the_fps_hint_and_sees_rate_control_updates() {
        let _guard = serialized();
        let hint = Arc::new(Mutex::new(None));
        let source: Box<dyn FrameSource> = Box::new(HintSource {
            inner: SyntheticSource::new(64, 64, 30),
            hint: Arc::clone(&hint),
        });
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");
        let mut handle = Pipeline::start(
            source,
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );
        let fps = hint
            .lock()
            .unwrap()
            .clone()
            .expect("follow_fps must be called before the capture thread starts");
        assert_eq!(fps.load(Ordering::Acquire), 30);
        handle.rate_control().set(RateTarget {
            bitrate_kbps: 2000,
            fps: 15,
        });
        assert_eq!(fps.load(Ordering::Acquire), 15);
        handle.stop();
    }

    #[test]
    fn rate_control_applies_pending_target() {
        let _guard = serialized();
        let source: Box<dyn FrameSource> = Box::new(SyntheticSource::new(64, 64, 30));
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");

        let mut handle = Pipeline::start(
            source,
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );

        handle.rate_control().set(RateTarget {
            bitrate_kbps: 500,
            fps: 30,
        });

        let received = drain_for(&mut handle, Duration::from_secs(1));
        handle.stop();

        assert!(
            received.len() >= 10,
            "expected pipeline to keep producing frames after set_rate, got {}",
            received.len()
        );
    }

    /// A source that hands out exactly one frame and then blocks, the way a
    /// static screen does on both real backends (GDI's `frame_unchanged`,
    /// ScreenCaptureKit's own change-only delivery): `next_frame` never
    /// returns again until the test tells it to via `unblock`, at which
    /// point it reports the source stopped so the capture thread's loop
    /// exits cleanly and `PipelineHandle::stop()` can join it.
    struct StaticScreenSource {
        served_first: bool,
        width: u32,
        height: u32,
        stop_signal: Arc<(Mutex<bool>, Condvar)>,
    }

    impl StaticScreenSource {
        fn new(width: u32, height: u32) -> (Self, Arc<(Mutex<bool>, Condvar)>) {
            let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
            (
                Self {
                    served_first: false,
                    width,
                    height,
                    stop_signal: Arc::clone(&stop_signal),
                },
                stop_signal,
            )
        }

        /// Tells the blocked `next_frame` call to give up and return an
        /// error, letting the capture thread exit.
        fn unblock(stop_signal: &Arc<(Mutex<bool>, Condvar)>) {
            let (lock, cvar) = &**stop_signal;
            *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            cvar.notify_all();
        }
    }

    /// Unblocks a `StaticScreenSource` when dropped. Declared after the
    /// pipeline handle, it drops first, so a failed assertion ends the test
    /// instead of hanging `PipelineHandle::drop` on the blocked capture
    /// thread (Release 0.6.2: `refine_burst_is_capped` hung macOS CI 30 min).
    struct UnblockOnDrop(Arc<(Mutex<bool>, Condvar)>);

    impl Drop for UnblockOnDrop {
        fn drop(&mut self) {
            StaticScreenSource::unblock(&self.0);
        }
    }

    impl FrameSource for StaticScreenSource {
        fn next_frame(&mut self) -> Result<RawFrame, crate::capture::CaptureError> {
            if !self.served_first {
                self.served_first = true;
                let len = self.width as usize * self.height as usize * 4;
                return Ok(RawFrame::Bgra {
                    width: self.width,
                    height: self.height,
                    data: vec![0u8; len],
                    stride: self.width as usize * 4,
                    ts: Instant::now(),
                });
            }
            let (lock, cvar) = &*self.stop_signal;
            let mut stopped = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*stopped {
                stopped = cvar
                    .wait(stopped)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            Err(crate::capture::CaptureError::Stopped)
        }

        fn size(&self) -> (u32, u32) {
            (self.width, self.height)
        }
    }

    /// A static-screen source that, unlike `StaticScreenSource`, honours
    /// `FrameSource::stop_signal` the way `ScapSource`/`GdiSource` do.
    struct SignalledStaticSource {
        served_first: bool,
        stop: Arc<AtomicBool>,
    }

    impl FrameSource for SignalledStaticSource {
        fn next_frame(&mut self) -> Result<RawFrame, crate::capture::CaptureError> {
            if !self.served_first {
                self.served_first = true;
                return Ok(RawFrame::Bgra {
                    width: 64,
                    height: 64,
                    data: vec![0u8; 64 * 64 * 4],
                    stride: 64 * 4,
                    ts: Instant::now(),
                });
            }
            loop {
                if self.stop.load(Ordering::Acquire) {
                    return Err(crate::capture::CaptureError::Stopped);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn size(&self) -> (u32, u32) {
            (64, 64)
        }

        fn stop_signal(&self) -> Option<Arc<AtomicBool>> {
            Some(Arc::clone(&self.stop))
        }
    }

    /// D58: a source that serves two frames and then fails.
    struct FailingSource {
        served: u32,
    }

    impl FrameSource for FailingSource {
        fn next_frame(&mut self) -> Result<RawFrame, crate::capture::CaptureError> {
            if self.served < 2 {
                self.served += 1;
                std::thread::sleep(Duration::from_millis(30));
                return Ok(RawFrame::Bgra {
                    width: 64,
                    height: 64,
                    data: vec![0u8; 64 * 64 * 4],
                    stride: 64 * 4,
                    ts: Instant::now(),
                });
            }
            Err(crate::capture::CaptureError::Backend("boom".into()))
        }

        fn size(&self) -> (u32, u32) {
            (64, 64)
        }
    }

    #[test]
    fn capture_failure_closes_the_frame_channel() {
        let _guard = serialized();
        // A current-thread runtime built by hand: the serialization guard
        // is a std `MutexGuard`, which must not be held across an `.await`
        // in an async test body (clippy `await_holding_lock`).
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");
        let mut handle = Pipeline::start(
            Box::new(FailingSource { served: 0 }),
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );

        let closed = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                while handle.frames.recv().await.is_some() {}
            })
            .await
        });
        assert!(
            closed.is_ok(),
            "the frame channel must close after the capture source fails"
        );
        // Joins both threads; a hang here would hang the test.
        handle.stop();
    }

    #[test]
    fn stop_unblocks_a_source_that_honours_the_stop_signal() {
        let _guard = serialized();
        let source = SignalledStaticSource {
            served_first: false,
            stop: Arc::new(AtomicBool::new(false)),
        };
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");
        let mut handle = Pipeline::start(
            Box::new(source),
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );

        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        handle.stop();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "stop() must wake a source blocked on a static screen, took {elapsed:?}"
        );
    }

    #[test]
    fn keyframe_request_gets_answered_even_with_no_new_frames() {
        let _guard = serialized();
        let (source, stop_signal) = StaticScreenSource::new(64, 64);
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");

        let mut handle = Pipeline::start(
            Box::new(source),
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );
        let _unblock = UnblockOnDrop(Arc::clone(&stop_signal));

        // The one frame the source serves, plus possibly refine repeats
        // (P-frames) after it.
        let first = drain_for(&mut handle, Duration::from_millis(300));
        assert!(!first.is_empty(), "expected the served frame");
        assert!(first[0].keyframe, "first encoded frame must be a keyframe");

        handle.request_keyframe();
        let repeats = drain_for(&mut handle, Duration::from_secs(2));
        assert!(
            repeats.iter().any(|f| f.keyframe),
            "expected a keyframe within 2s of request_keyframe() despite no new \
             frames from the source, got {} frames",
            repeats.len()
        );
        assert!(
            handle.stats.keyframe_repeats.load(Ordering::Relaxed) >= 1,
            "expected keyframe_repeats to have counted the repeat"
        );

        StaticScreenSource::unblock(&stop_signal);
        handle.stop();
    }

    #[test]
    fn no_keyframe_repeat_without_a_pending_request() {
        let _guard = serialized();
        let (source, stop_signal) = StaticScreenSource::new(64, 64);
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");

        let mut handle = Pipeline::start(
            Box::new(source),
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );
        let _unblock = UnblockOnDrop(Arc::clone(&stop_signal));

        let first = drain_for(&mut handle, Duration::from_millis(300));
        assert!(!first.is_empty(), "expected the served frame");
        assert!(first[0].keyframe, "first encoded frame must be a keyframe");

        // No `request_keyframe()` call this time: with the source blocked,
        // only refine/idle P-frame repeats may arrive, never a keyframe.
        let idle = drain_for(&mut handle, Duration::from_secs(2));
        assert!(
            first[1..].iter().chain(idle.iter()).all(|f| !f.keyframe),
            "expected no keyframes without a pending keyframe request"
        );
        assert_eq!(
            handle.stats.keyframe_repeats.load(Ordering::Relaxed),
            0,
            "expected no keyframe repeats without a request"
        );

        StaticScreenSource::unblock(&stop_signal);
        handle.stop();
    }

    #[test]
    fn idle_pulse_sends_p_frames_on_a_static_screen() {
        let _guard = serialized();
        let (source, stop_signal) = StaticScreenSource::new(64, 64);
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");
        let mut handle = Pipeline::start(
            Box::new(source),
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );
        let _unblock = UnblockOnDrop(Arc::clone(&stop_signal));

        // First real frame, then silence: a pulse must follow on its own.
        let frames = drain_until(&mut handle, Duration::from_secs(10), |f| f.len() >= 2);
        assert!(
            frames.len() >= 2,
            "expected an idle pulse, got {}",
            frames.len()
        );
        assert!(frames[0].keyframe, "first frame must be a keyframe");
        assert!(!frames[1].keyframe, "idle pulse must be a P-frame");
        assert!(handle.stats.idle_repeats.load(Ordering::Relaxed) >= 1);
        assert_eq!(handle.stats.keyframe_repeats.load(Ordering::Relaxed), 0);

        StaticScreenSource::unblock(&stop_signal);
        handle.stop();
    }

    #[test]
    fn refine_burst_follows_content_then_stops() {
        let _guard = serialized();
        let (source, stop_signal) = StaticScreenSource::new(64, 64);
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");
        let mut handle = Pipeline::start(
            Box::new(source),
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );
        let _unblock = UnblockOnDrop(Arc::clone(&stop_signal));

        // The first frame, then an idle repeat well before the 1 s pulse.
        let head = drain_until(&mut handle, Duration::from_millis(900), |f| f.len() >= 2);
        assert!(
            head.len() >= 2,
            "expected a refine repeat soon after content"
        );
        assert!(head[0].keyframe, "first frame must be a keyframe");
        assert!(
            head[1].data.len() < REFINE_DONE_BYTES,
            "flat static image should converge immediately, got {} bytes",
            head[1].data.len()
        );

        // The tiny repeat ended the burst: from here on only the 1 s pulse
        // may land (at most 1 extra frame in ~800 ms, not ~8).
        let tail = drain_for(&mut handle, Duration::from_millis(800));
        assert!(
            tail.len() <= 1,
            "refine burst must stop on a converged frame, got {} more frames",
            tail.len()
        );

        StaticScreenSource::unblock(&stop_signal);
        handle.stop();
    }

    /// Encodes every frame as a fixed 4096-byte P-frame (a keyframe on
    /// request): a never-converging encoder for the refine cap.
    struct BigRepeatEncoder;

    impl Encoder for BigRepeatEncoder {
        fn encode(
            &mut self,
            frame: &RawFrame,
            force_keyframe: bool,
        ) -> Result<Option<EncodedFrame>, crate::encode::EncodeError> {
            Ok(Some(EncodedFrame {
                data: vec![0u8; 4096],
                keyframe: force_keyframe,
                ts: Instant::now(),
                captured_at: frame.ts(),
            }))
        }

        fn set_rate(&mut self, _target: RateTarget) -> Result<(), crate::encode::EncodeError> {
            Ok(())
        }
    }

    #[test]
    fn refine_burst_is_capped() {
        let _guard = serialized();
        let (source, stop_signal) = StaticScreenSource::new(64, 64);
        let mut handle = Pipeline::start(
            Box::new(source),
            Box::new(BigRepeatEncoder),
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );
        let _unblock = UnblockOnDrop(Arc::clone(&stop_signal));

        let head = drain_until(&mut handle, Duration::from_secs(5), |f| !f.is_empty());
        assert_eq!(head.len(), 1, "expected the first frame");
        // Burst: REFINE_MAX_REPEATS repeats at <= 10 fps (~1.5 s). Waited
        // for by condition, not a fixed window: a slow CI runner may need
        // longer to finish it.
        let deadline = Instant::now() + Duration::from_secs(15);
        while handle.stats.idle_repeats.load(Ordering::Relaxed) < u64::from(REFINE_MAX_REPEATS)
            && Instant::now() < deadline
        {
            let _ = drain_for(&mut handle, Duration::from_millis(50));
        }
        let burst = handle.stats.idle_repeats.load(Ordering::Relaxed);
        assert!(
            burst >= u64::from(REFINE_MAX_REPEATS),
            "expected a full burst of {REFINE_MAX_REPEATS} repeats, got {burst}"
        );
        // After the burst only the 1 s pulses may follow.
        let _ = drain_for(&mut handle, Duration::from_millis(2500));
        let repeats = handle.stats.idle_repeats.load(Ordering::Relaxed);
        assert!(
            repeats <= u64::from(REFINE_MAX_REPEATS) + 3,
            "burst must be capped, got {repeats} repeats"
        );

        StaticScreenSource::unblock(&stop_signal);
        handle.stop();
    }

    #[test]
    fn idle_pulse_waits_for_the_first_frame() {
        let _guard = serialized();
        let (mut source, stop_signal) = StaticScreenSource::new(64, 64);
        // A source that never produces anything.
        source.served_first = true;
        let cfg = EncoderConfig {
            width: 64,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
            keyframe_interval_frames: 60,
            max_qp: None,
        };
        let (encoder, _kind) =
            build_encoder(Some(EncoderKind::OpenH264), cfg).expect("encoder init");
        let mut handle = Pipeline::start(
            Box::new(source),
            encoder,
            RateTarget {
                bitrate_kbps: 2000,
                fps: 30,
            },
        );
        let _unblock = UnblockOnDrop(Arc::clone(&stop_signal));

        let frames = drain_for(&mut handle, Duration::from_millis(2500));
        assert!(
            frames.is_empty(),
            "no frame may appear before the first capture"
        );
        assert_eq!(handle.stats.idle_repeats.load(Ordering::Relaxed), 0);

        StaticScreenSource::unblock(&stop_signal);
        handle.stop();
    }

    #[test]
    fn overrun_needs_a_whole_frame_interval_of_busy_encoder() {
        let base = Instant::now();
        // Not busy (waiting on the slot): never an overrun.
        assert!(!is_overrun(None, at(base, 500), 30));
        // The 0.2.0 live log: ~28 ms per frame against a 125 ms (8 fps) or
        // 33 ms (30 fps) budget keeps up.
        assert!(!is_overrun(Some(base), at(base, 28), 8));
        assert!(!is_overrun(Some(base), at(base, 28), 30));
        // Busy past the interval: the encoder can't sustain the target.
        assert!(is_overrun(Some(base), at(base, 34), 30));
        assert!(is_overrun(Some(base), at(base, 125), 8));
        // A zero fps must not divide by zero; it behaves like 1 fps.
        assert!(!is_overrun(Some(base), at(base, 999), 0));
        assert!(is_overrun(Some(base), at(base, 1000), 0));
    }

    /// Hands out a tiny frame every `interval`, much faster than any target
    /// fps -- the WGC case (frames at the monitor's refresh rate).
    struct FastSource {
        interval: Duration,
    }

    impl FrameSource for FastSource {
        fn next_frame(&mut self) -> Result<RawFrame, crate::capture::CaptureError> {
            std::thread::sleep(self.interval);
            Ok(RawFrame::Bgra {
                width: 16,
                height: 16,
                data: vec![0u8; 16 * 16 * 4],
                stride: 16 * 4,
                ts: Instant::now(),
            })
        }

        fn size(&self) -> (u32, u32) {
            (16, 16)
        }
    }

    /// Records `set_max_qp` calls into a shared log; encodes dummy frames.
    struct QpRecordingEncoder {
        calls: Arc<Mutex<Vec<Option<u8>>>>,
    }

    impl Encoder for QpRecordingEncoder {
        fn encode(
            &mut self,
            frame: &RawFrame,
            force_keyframe: bool,
        ) -> Result<Option<EncodedFrame>, crate::encode::EncodeError> {
            Ok(Some(EncodedFrame {
                data: vec![0u8; 8],
                keyframe: force_keyframe,
                ts: Instant::now(),
                captured_at: frame.ts(),
            }))
        }

        fn set_rate(&mut self, _target: RateTarget) -> Result<(), crate::encode::EncodeError> {
            Ok(())
        }

        fn set_max_qp(&mut self, max_qp: Option<u8>) -> Result<(), crate::encode::EncodeError> {
            self.calls
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(max_qp);
            Ok(())
        }
    }

    #[test]
    fn rate_control_staged_max_qp_reaches_the_encoder() {
        let _guard = serialized();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut handle = Pipeline::start(
            Box::new(SyntheticSource::new(64, 64, 30)),
            Box::new(QpRecordingEncoder {
                calls: Arc::clone(&calls),
            }),
            RateTarget {
                bitrate_kbps: 1000,
                fps: 30,
            },
        );
        handle.rate_control().set_max_qp(Some(28));
        let _ = drain_for(&mut handle, Duration::from_secs(1));
        handle.stop();
        assert_eq!(
            *calls.lock().unwrap_or_else(|p| p.into_inner()),
            vec![Some(28)]
        );
    }

    /// An encoder that takes `cost` per frame and produces a few dummy bytes.
    struct SlowEncoder {
        cost: Duration,
    }

    impl Encoder for SlowEncoder {
        fn encode(
            &mut self,
            frame: &RawFrame,
            force_keyframe: bool,
        ) -> Result<Option<EncodedFrame>, crate::encode::EncodeError> {
            std::thread::sleep(self.cost);
            Ok(Some(EncodedFrame {
                data: vec![0u8; 8],
                keyframe: force_keyframe,
                ts: Instant::now(),
                captured_at: frame.ts(),
            }))
        }

        fn set_rate(&mut self, _target: RateTarget) -> Result<(), crate::encode::EncodeError> {
            Ok(())
        }
    }

    fn run_slow_encoder(cost_ms: u64, fps: u32) -> (u64, u64) {
        let mut handle = Pipeline::start(
            Box::new(FastSource {
                interval: Duration::from_millis(5),
            }),
            Box::new(SlowEncoder {
                cost: Duration::from_millis(cost_ms),
            }),
            RateTarget {
                bitrate_kbps: 1000,
                fps,
            },
        );
        let _ = drain_for(&mut handle, Duration::from_secs(1));
        handle.stop();
        (
            handle.stats.overwritten.load(Ordering::Relaxed),
            handle.stats.overruns.load(Ordering::Relaxed),
        )
    }

    #[test]
    fn fast_source_alone_is_not_an_encoder_overrun() {
        let _guard = serialized();
        // 40 ms per frame against a 200 ms budget (5 fps): frames get
        // overwritten during every encode, yet the encoder keeps up.
        let (overwritten, overruns) = run_slow_encoder(40, 5);
        assert!(overwritten > 0, "a 200 fps source must overwrite frames");
        assert_eq!(overruns, 0, "overwritten={overwritten}");
    }

    #[test]
    fn encoder_slower_than_the_frame_interval_is_an_overrun() {
        let _guard = serialized();
        // 60 ms per frame against a 33 ms budget (30 fps).
        let (overwritten, overruns) = run_slow_encoder(60, 30);
        assert!(overruns > 0, "overwritten={overwritten}, overruns=0");
        assert!(overruns <= overwritten);
    }
}
