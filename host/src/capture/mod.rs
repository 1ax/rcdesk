//! Frame sources: something that produces raw video frames for the encode
//! stage. `scap` (macOS/Windows) is the real backend; `synthetic` is a
//! platform-independent generator used by tests, CI and local development on
//! machines without screen-recording permission.

use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub mod synthetic;

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod scap;

#[cfg(target_os = "windows")]
pub mod gdi;

#[cfg(target_os = "linux")]
pub mod x11;

/// A single raw (unencoded) video frame captured from a source.
///
/// `Nv12` is what `scap` hands us on macOS (biplanar 4:2:0, Y + interleaved
/// CbCr). `Bgra` is used by Windows and X11 (packed BGRA8).
#[derive(Debug, Clone)]
pub enum RawFrame {
    Nv12 {
        width: u32,
        height: u32,
        y: Vec<u8>,
        y_stride: usize,
        uv: Vec<u8>,
        uv_stride: usize,
        ts: Instant,
    },
    Bgra {
        width: u32,
        height: u32,
        data: Vec<u8>,
        stride: usize,
        ts: Instant,
    },
}

impl RawFrame {
    /// Capture timestamp, used by the pipeline to track capture-to-encode
    /// latency (see ARCHITECTURE.md §12 latency targets).
    pub fn ts(&self) -> Instant {
        match self {
            RawFrame::Nv12 { ts, .. } | RawFrame::Bgra { ts, .. } => *ts,
        }
    }

    /// Overwrites the capture timestamp. Used by the pipeline's encode
    /// thread when it re-encodes the last captured frame as a keyframe
    /// after a capture timeout (see `pipeline::mod`): the frame's bytes are
    /// stale, but RTP timing derives from this timestamp, so replaying the
    /// original one would confuse the client's jitter buffer -- it has to
    /// read "now".
    pub fn set_ts(&mut self, new_ts: Instant) {
        match self {
            RawFrame::Nv12 { ts, .. } | RawFrame::Bgra { ts, .. } => *ts = new_ts,
        }
    }
}

/// Something that produces a sequence of raw frames, one call at a time.
///
/// Implementations may block inside `next_frame` (e.g. waiting for the next
/// screen update); callers are expected to run them on a dedicated thread.
pub trait FrameSource: Send {
    fn next_frame(&mut self) -> Result<RawFrame, CaptureError>;
    fn size(&self) -> (u32, u32);

    /// Shared flag a `FrameSource` polls so a `next_frame` that would otherwise block
    /// forever (static screen: SCK/WGC deliver only on change, GDI loops on
    /// `frame_unchanged`) returns `Err(CaptureError::Stopped)` promptly once
    /// `PipelineHandle::stop` raises it from another thread. `None` for sources whose
    /// `next_frame` is bounded on its own (`SyntheticSource`).
    fn stop_signal(&self) -> Option<Arc<AtomicBool>> {
        None
    }

    /// Hands the source the shared target fps (`pipeline::RateControl`), which
    /// adaptation and presets change at runtime. A source MAY lower its capture
    /// rate to this value to save CPU; it must never exceed its own configured
    /// rate. The default ignores the hint (sources that block on the OS for
    /// frames, or are cheap, need no throttling).
    fn follow_fps(&mut self, _fps: Arc<AtomicU32>) {}
}

/// A capturable display, as reported by the OS.
///
/// `x`/`y`/`width`/`height` describe the display's rectangle in the OS's
/// global coordinate system, in the same units input injection uses
/// (`CGEvent` points on macOS, physical pixels of the virtual screen on
/// Windows; the process is DPI-aware, see `platform::windows::dpi`). This is
/// *not* the size of the captured frame, which can be larger on a Retina
/// display.
#[derive(Debug, Clone)]
pub struct DisplayInfo {
    pub id: u32,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// The display a session should capture when the caller didn't ask for a
/// specific one: the primary display, or the first one if none is marked
/// primary.
pub fn default_display(displays: &[DisplayInfo]) -> Option<&DisplayInfo> {
    displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("screen recording permission not granted")]
    PermissionDenied,
    #[error("screen capture is not supported on this platform")]
    Unsupported,
    #[error("capture backend error: {0}")]
    Backend(String),
    #[error("capture source stopped")]
    Stopped,
}

/// Lists capturable displays. The macOS implementation uses `scap` and requires screen-recording
/// permission to be granted already: this never prompts (there is nobody to
/// click the dialog on a headless/CI/terminal session), it just reports the
/// permission is missing.
#[cfg(target_os = "macos")]
pub fn list_displays() -> Result<Vec<DisplayInfo>, CaptureError> {
    if !::scap::is_supported() {
        return Err(CaptureError::Unsupported);
    }
    if !::scap::has_permission() {
        return Err(CaptureError::PermissionDenied);
    }

    Ok(::scap::get_all_targets()
        .into_iter()
        .filter_map(|target| match target {
            ::scap::Target::Display(display) => {
                let bounds = display.raw_handle.bounds();
                Some(DisplayInfo {
                    id: display.id,
                    title: display.title,
                    x: bounds.origin.x as i32,
                    y: bounds.origin.y as i32,
                    width: bounds.size.width as u32,
                    height: bounds.size.height as u32,
                    primary: display.raw_handle.is_main(),
                })
            }
            ::scap::Target::Window(_) => None,
        })
        .collect())
}

/// Lists capturable displays via `EnumDisplayMonitors` (see
/// `platform::windows::monitors` for why not `scap`).
#[cfg(target_os = "windows")]
pub fn list_displays() -> Result<Vec<DisplayInfo>, CaptureError> {
    crate::platform::windows::monitors::list()
}

#[cfg(target_os = "linux")]
pub fn list_displays() -> Result<Vec<DisplayInfo>, CaptureError> {
    x11::list_displays()
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn list_displays() -> Result<Vec<DisplayInfo>, CaptureError> {
    Err(CaptureError::Unsupported)
}

/// Fixed-rate pacing shared by `FrameSource` implementations that must poll
/// on a timer instead of blocking on the OS for the next frame (used by
/// [`gdi::GdiSource`] -- `synthetic::SyntheticSource` has its own copy of
/// this exact logic since it predates this type and is out of scope here to
/// change; `scap::ScapSource` needs no pacer at all, `get_next_frame` blocks
/// until the OS has a frame ready).
pub struct FramePacer {
    next_tick: Instant,
    interval: Duration,
}

impl FramePacer {
    /// How many intervals behind schedule `wait` tolerates (catching up
    /// with shorter sleeps) before snapping the schedule to `now`.
    const CATCH_UP_LIMIT: u32 = 4;

    /// `fps` of 0 is treated as 1 (a single frame per second) rather than
    /// producing a zero/infinite interval.
    pub fn new(fps: u32) -> Self {
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
        Self {
            next_tick: Instant::now(),
            interval,
        }
    }

    /// Changes the tick rate (`fps` of 0 is treated as 1) without a jerk in
    /// the schedule: the already-planned next tick is re-based from the old
    /// interval to the new one, so raising fps does not wait out the old long
    /// interval and lowering it does not fire a frame early.
    pub fn set_fps(&mut self, fps: u32) {
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
        if interval == self.interval {
            return;
        }
        let base = self
            .next_tick
            .checked_sub(self.interval)
            .unwrap_or(self.next_tick);
        self.next_tick = base + interval;
        self.interval = interval;
    }

    /// Blocks until the next scheduled tick, then advances the schedule by
    /// one interval.
    ///
    /// Ordinary lateness (an oversleeping `thread::sleep`, a slow capture
    /// call, a busy machine) is absorbed by the fixed schedule: the next few
    /// calls simply sleep less, so the average rate stays at `fps`. Only when
    /// the caller has fallen behind by more than `CATCH_UP_LIMIT` intervals
    /// (e.g. a source built long before its capture thread started) is the
    /// schedule snapped to `now` instead of advancing from the old baseline
    /// -- otherwise the next several calls would all return instantly in a
    /// burst of duplicate/stale frames to "catch up".
    pub fn wait(&mut self) {
        let now = Instant::now();
        if now < self.next_tick {
            std::thread::sleep(self.next_tick - now);
        } else if now - self.next_tick > self.interval * Self::CATCH_UP_LIMIT {
            self.next_tick = now;
        }
        self.next_tick += self.interval;
    }
}

/// `true` if `cur` is byte-for-byte identical to the previous frame, i.e.
/// nothing changed on screen and encoding it again would be wasted work.
/// `None` (no previous frame yet, e.g. the first frame) is never
/// "unchanged".
pub fn frame_unchanged(prev: Option<&[u8]>, cur: &[u8]) -> bool {
    matches!(prev, Some(p) if p == cur)
}

#[cfg(test)]
mod raw_frame_tests {
    use super::*;

    #[test]
    fn set_ts_overwrites_the_capture_timestamp() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(50);
        let mut frame = RawFrame::Bgra {
            width: 2,
            height: 2,
            data: vec![0; 16],
            stride: 8,
            ts: t0,
        };
        assert_eq!(frame.ts(), t0);
        frame.set_ts(t1);
        assert_eq!(frame.ts(), t1);
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;

    fn display(id: u32, primary: bool) -> DisplayInfo {
        DisplayInfo {
            id,
            title: format!("Display {id}"),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            primary,
        }
    }

    #[test]
    fn default_display_is_none_for_an_empty_list() {
        assert!(default_display(&[]).is_none());
    }

    #[test]
    fn default_display_picks_primary_even_when_not_first() {
        let displays = [display(1, false), display(2, true)];
        assert_eq!(default_display(&displays).unwrap().id, 2);
    }

    #[test]
    fn default_display_falls_back_to_first_when_none_primary() {
        let displays = [display(1, false), display(2, false)];
        assert_eq!(default_display(&displays).unwrap().id, 1);
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn wait_paces_at_the_configured_fps() {
        let mut pacer = FramePacer::new(100); // 10ms interval
        let start = Instant::now();
        pacer.wait();
        pacer.wait();
        assert!(
            start.elapsed() >= Duration::from_millis(10),
            "two waits at 100fps should take at least one 10ms interval"
        );
    }

    #[test]
    fn wait_resets_schedule_after_falling_behind_instead_of_bursting() {
        let mut pacer = FramePacer::new(100); // 10ms interval
        pacer.wait();

        // Simulate the caller falling far behind (e.g. a slow capture call)
        // without the pacer's own knowledge.
        std::thread::sleep(Duration::from_millis(50));

        let before = Instant::now();
        pacer.wait();
        // Falling behind must not leave a backlog of already-due ticks: the
        // next scheduled tick has to be at or after "now", so the *next*
        // call to `wait()` sleeps again instead of returning instantly too.
        assert!(
            pacer.next_tick >= before,
            "pacer must not owe a backlog of ticks after falling behind"
        );
    }

    #[test]
    fn set_fps_changes_the_interval_and_rebases_the_next_tick() {
        let mut pacer = FramePacer::new(10); // 100ms
        let planned = pacer.next_tick;
        pacer.set_fps(100); // 10ms
        assert_eq!(pacer.interval, Duration::from_millis(10));
        assert!(
            pacer.next_tick < planned,
            "raising fps must not wait longer"
        );
        pacer.set_fps(10);
        assert_eq!(pacer.interval, Duration::from_millis(100));
        assert_eq!(pacer.next_tick, planned, "lowering fps restores the tick");
    }

    #[test]
    fn set_fps_zero_is_treated_as_one() {
        let mut pacer = FramePacer::new(30);
        pacer.set_fps(0);
        assert_eq!(pacer.interval, Duration::from_secs(1));
    }

    #[test]
    fn frame_unchanged_is_false_with_no_previous_frame() {
        assert!(!frame_unchanged(None, &[1, 2, 3]));
    }

    #[test]
    fn frame_unchanged_is_true_for_identical_bytes() {
        let prev = vec![1u8, 2, 3, 4];
        let cur = vec![1u8, 2, 3, 4];
        assert!(frame_unchanged(Some(&prev), &cur));
    }

    #[test]
    fn frame_unchanged_is_false_when_a_byte_differs() {
        let prev = vec![1u8, 2, 3, 4];
        let cur = vec![1u8, 2, 3, 5];
        assert!(!frame_unchanged(Some(&prev), &cur));
    }
}
