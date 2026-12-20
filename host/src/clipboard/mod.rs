//! Clipboard text and Linux PNG sync: the host watches its own clipboard on
//! a dedicated thread -- like `crate::cursor`'s `CursorSource`/`watch`, so a
//! blocking platform call never stalls the tokio runtime -- and reports
//! every change to its owner (`crate::signaling`), which sends it down the
//! `control` data channel as `proto::control::ControlMessage::ClipboardText`.
//! The reverse direction (client -> host, `proto::input::InputMessage::ClipboardText`
//! on the `input` channel) is applied directly by `crate::signaling::handle_session_event`,
//! not through this module's watcher.
//!
//! Since slice 3.4c the watcher also reports copied *files* (Finder/Explorer
//! Cmd/Ctrl+C): when the clipboard holds a file list it is reported as
//! `ClipboardEvent::Files` INSTEAD of text (Finder puts the file name on the
//! clipboard as text too, which must not reach the client), and the owner
//! forwards it to `crate::files` as a download offer. This needs both
//! clipboard sync (no `--no-clipboard`) and file transfer (no `--no-files`);
//! `ClipboardSync::set_files_enabled` switches it off otherwise.
//!
//! Privacy: clipboard *content* must never reach the logs, at any level,
//! including `Debug` output of the wire messages -- only lengths are ever
//! logged. See `crate::signaling` for how `ControlMessage`/`InputMessage`
//! logging sites are guarded against printing a `ClipboardText` payload.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use sha2::Digest;
use tokio::sync::mpsc;

pub mod agent_files;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

/// Clipboard text longer than this (UTF-8 bytes) is never synchronized in
/// either direction -- dropped with a `warn` giving only the length.
pub const MAX_CLIPBOARD_BYTES: usize = 200_000;

/// Largest PNG clipboard image transferred in either direction. Images travel
/// in chunks, so this limit is independent of WebRTC's single-message limit.
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Raw bytes in one base64-encoded image chunk.
pub const CLIPBOARD_IMAGE_CHUNK_BYTES: usize = 512;

/// How often `watch` polls the OS change counter. Cheap (a single integer
/// read), so 250ms is frequent enough to feel instant without wasting CPU.
pub const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Something that can read/write the host OS's clipboard *text* and report
/// whether it changed, via a cheap OS-provided change counter (`NSPasteboard`
/// `changeCount` on macOS, `GetClipboardSequenceNumber` on Windows) rather
/// than reading the clipboard itself on every poll.
pub trait ClipboardBackend: Send {
    /// The OS's current clipboard change counter. Monotonically increasing
    /// in practice, but callers should only ever compare it for equality
    /// (see `ClipboardSync::poll`), never assume a fixed step size.
    fn change_count(&mut self) -> u64;
    /// Reads the current clipboard text. `None` means there is no text on
    /// the clipboard right now (e.g. an image was copied instead, or it's
    /// empty) -- a normal, expected outcome, not logged here. A genuine
    /// platform failure is logged (`warn`, without any clipboard content) by
    /// the implementation itself before returning `None`.
    fn get_text(&mut self) -> Option<String>;
    /// Reads the list of file paths currently copied on the clipboard
    /// (slice 3.4c). `None` when there are no files (empty list, text or an
    /// image on the clipboard); a genuine platform failure is logged (`warn`,
    /// without any paths) by the implementation before returning `None`.
    fn get_file_list(&mut self) -> Option<Vec<PathBuf>>;
    /// Reads a PNG-encoded clipboard image. `None` means there is no image.
    fn get_image(&mut self) -> Option<Vec<u8>> {
        None
    }
    /// Writes `text` to the clipboard.
    fn set_text(&mut self, text: &str) -> anyhow::Result<()>;
    /// Writes a PNG-encoded image to the clipboard.
    fn set_image(&mut self, _png: &[u8]) -> anyhow::Result<()> {
        anyhow::bail!("clipboard images are not supported on this platform")
    }
}

/// What `ClipboardSync::poll` found on the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// New clipboard text to send to the client.
    Text(String),
    /// A PNG-encoded image was copied.
    Image(Vec<u8>),
    /// Files were copied: offer them for download.
    Files(Vec<PathBuf>),
    /// The clipboard no longer holds the files reported before.
    NoFiles,
}

/// Pure change-detection/dedup logic over a `ClipboardBackend`, with no
/// threads of its own -- `watch` below drives it from a dedicated thread the
/// same way `crate::cursor::watch` drives a `CursorSource`.
pub struct ClipboardSync {
    backend: Box<dyn ClipboardBackend>,
    /// The change counter as of the last time it was observed (construction,
    /// or the last `poll`/`apply_remote`). Never `None` -- the base is taken
    /// at construction precisely so the clipboard's *starting* content is
    /// never treated as a "change" (see `new`).
    last_count: u64,
    /// The last text this session either sent (`poll`) or applied
    /// (`apply_remote`), used to dedup identical text arriving again from
    /// either direction.
    last_text: Option<String>,
    /// Hash of the last image sent or applied, used to suppress repeats and echoes.
    last_image: Option<[u8; 32]>,
    /// Whether file lists are reported (see `set_files_enabled`).
    files_enabled: bool,
    /// Whether the last reported file list is still on the clipboard as far
    /// as we know (so a following change reports `NoFiles`).
    had_files: bool,
    /// Set when `apply_remote` overwrote a file list that was on the
    /// clipboard: the offer is withdrawn, but `NoFiles` has not been
    /// reported yet (the write is re-synced into `last_count`, so `poll`
    /// would never see it as a change).
    files_revoked: bool,
}

impl ClipboardSync {
    /// Wraps `backend`. Reads only the current change counter, not the
    /// clipboard's text -- so whatever is already on the clipboard when a
    /// session starts is never sent to the client; only a *subsequent*
    /// change is.
    pub fn new(mut backend: Box<dyn ClipboardBackend>) -> Self {
        let last_count = backend.change_count();
        ClipboardSync {
            backend,
            last_count,
            last_text: None,
            last_image: None,
            files_enabled: false,
            had_files: false,
            files_revoked: false,
        }
    }

    /// Enables reporting copied files (`ClipboardEvent::Files`/`NoFiles`).
    /// Off by default: then a file copy is treated as plain text, as before.
    pub fn set_files_enabled(&mut self, enabled: bool) {
        self.files_enabled = enabled;
    }

    /// Checks whether the clipboard changed since the last `poll`/`new`, and
    /// if so, what is worth sending. Empty in every case that isn't a new
    /// file list, a "files are gone" notice, or a new, non-empty,
    /// size-limited, actually-different piece of text (unchanged counter,
    /// read failure, empty, over `MAX_CLIPBOARD_BYTES`, or identical to what
    /// was last seen). A file list replaces the text of the same change.
    pub fn poll(&mut self) -> Vec<ClipboardEvent> {
        let mut events = Vec::new();
        if self.files_revoked {
            self.files_revoked = false;
            events.push(ClipboardEvent::NoFiles);
        }
        let count = self.backend.change_count();
        if count == self.last_count {
            return events;
        }
        self.last_count = count;

        if self.files_enabled {
            match self.backend.get_file_list() {
                Some(list) => {
                    self.had_files = true;
                    // The text of a file copy is never sent, so the same
                    // text copied later must not look like a duplicate.
                    self.last_text = None;
                    self.last_image = None;
                    return vec![ClipboardEvent::Files(list)];
                }
                None if self.had_files => {
                    self.had_files = false;
                    events.push(ClipboardEvent::NoFiles);
                }
                None => {}
            }
        }

        if let Some(png) = self.backend.get_image() {
            self.last_text = None;
            if png.is_empty() || png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                tracing::warn!(
                    len = png.len(),
                    "clipboard image too large to sync, skipping"
                );
                self.last_image = None;
                return events;
            }
            let hash = sha2::Sha256::digest(&png).into();
            if self.last_image == Some(hash) {
                return events;
            }
            self.last_image = Some(hash);
            events.push(ClipboardEvent::Image(png));
            return events;
        }
        self.last_image = None;

        let Some(text) = self.backend.get_text() else {
            // Something without text (an image, an empty clipboard) replaced
            // the known text, so the same text arriving later from the
            // client is a real change, not a duplicate.
            self.last_text = None;
            return events;
        };
        if Some(&text) == self.last_text.as_ref() {
            return events;
        }
        if text.is_empty() {
            self.last_text = None;
            return events;
        }
        if text.len() > MAX_CLIPBOARD_BYTES {
            tracing::warn!(
                len = text.len(),
                "clipboard text too large to sync, skipping"
            );
            self.last_text = None;
            return events;
        }

        self.last_text = Some(text.clone());
        events.push(ClipboardEvent::Text(text));
        events
    }

    /// Applies clipboard text that arrived from the remote side (client ->
    /// host) to this host's clipboard.
    pub fn apply_remote(&mut self, text: &str) {
        if text.len() > MAX_CLIPBOARD_BYTES {
            tracing::warn!(
                len = text.len(),
                "incoming clipboard text too large to apply, skipping"
            );
            return;
        }
        // A duplicate only while the clipboard still holds it: if anything
        // was copied on the host since (files in Finder, an image), even a
        // change `poll` has not seen yet, the client's text must replace it.
        if Some(text) == self.last_text.as_deref() && self.backend.change_count() == self.last_count
        {
            tracing::info!(len = text.len(), "clipboard text from client unchanged");
            return;
        }
        if let Err(err) = self.backend.set_text(text) {
            // Not recorded as `last_text`: the client resending the same
            // text (e.g. on its next Cmd+V) must get another try.
            tracing::warn!(error = %err, "failed to write clipboard text");
            return;
        }
        self.last_text = Some(text.to_string());
        self.last_image = None;
        if self.had_files {
            // The write replaced the copied files; tell the client at the
            // next `poll`, which will not see this as a change.
            self.had_files = false;
            self.files_revoked = true;
        }
        // Re-read the counter *after* writing so this session's own write
        // doesn't come back around as a "remote change" on the next `poll`
        // (an echo) -- writing the clipboard bumps the OS's change counter
        // too, same as any other write to it.
        self.last_count = self.backend.change_count();
        tracing::info!(len = text.len(), "clipboard text from client applied");
    }

    /// Applies a complete PNG image received from the client. The change
    /// counter is re-read after writing so the image is not sent back.
    pub fn apply_remote_image(&mut self, png: &[u8]) {
        if png.is_empty() || png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            tracing::warn!(
                len = png.len(),
                "incoming clipboard image has an invalid size, skipping"
            );
            return;
        }
        let hash = sha2::Sha256::digest(png).into();
        if self.last_image == Some(hash) && self.backend.change_count() == self.last_count {
            tracing::info!(len = png.len(), "clipboard image from client unchanged");
            return;
        }
        if let Err(err) = self.backend.set_image(png) {
            tracing::warn!(error = %err, "failed to write clipboard image");
            return;
        }
        self.last_text = None;
        self.last_image = Some(hash);
        if self.had_files {
            self.had_files = false;
            self.files_revoked = true;
        }
        self.last_count = self.backend.change_count();
        tracing::info!(len = png.len(), "clipboard image from client applied");
    }
}

pub struct IncomingClipboardImage {
    id: u32,
    size: usize,
    data: Vec<u8>,
}

impl IncomingClipboardImage {
    pub fn new(id: u32, size: u32) -> Option<Self> {
        let size = usize::try_from(size)
            .ok()
            .filter(|size| *size > 0 && *size <= MAX_CLIPBOARD_IMAGE_BYTES)?;
        Some(Self {
            id,
            size,
            data: Vec::with_capacity(size),
        })
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn push_base64(&mut self, encoded: &str) -> bool {
        use base64::Engine as _;
        let Ok(chunk) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
            return false;
        };
        if chunk.len() > CLIPBOARD_IMAGE_CHUNK_BYTES
            || self.data.len().saturating_add(chunk.len()) > self.size
        {
            return false;
        }
        self.data.extend_from_slice(&chunk);
        true
    }

    pub fn finish(self) -> Option<Vec<u8>> {
        (self.data.len() == self.size).then_some(self.data)
    }
}

/// Owns the dedicated thread started by `watch`. Dropping it stops the
/// thread (mirrors `crate::cursor::CursorWatcher`).
pub struct ClipboardWatcher {
    /// Every event `ClipboardSync::poll` reported, most recent last.
    pub rx: mpsc::Receiver<ClipboardEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Starts a dedicated thread that calls `sync.poll()` every `period` and
/// pushes every reported event onto the returned watcher's `rx`.
///
/// The channel has capacity 4 and uses `try_send`, the same best-effort
/// reasoning as `crate::cursor::watch`: if a consumer falls behind, only the
/// most recent unsent text actually matters, and `ClipboardSync` itself
/// already dedups, so a dropped send is harmless.
pub fn watch(sync: Arc<Mutex<ClipboardSync>>, period: Duration) -> ClipboardWatcher {
    let (tx, rx) = mpsc::channel(4);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread = thread::spawn(move || watch_loop(sync, period, &tx, &thread_stop));
    ClipboardWatcher {
        rx,
        stop,
        thread: Some(thread),
    }
}

fn watch_loop(
    sync: Arc<Mutex<ClipboardSync>>,
    period: Duration,
    tx: &mpsc::Sender<ClipboardEvent>,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::Relaxed) {
        let changed = {
            let mut sync = sync.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            sync.poll()
        };
        for event in changed {
            // Best-effort: see `watch`'s doc comment.
            let _ = tx.try_send(event);
        }
        thread::sleep(period);
    }
}

/// A `ClipboardBackend` used only in tests: a fake clipboard whose change
/// counter and text are driven explicitly by the test (`set_remote_change`),
/// with an observable log of `set_text` calls -- the same shape as
/// `crate::input`'s `FakeInjector`. Exposed here (not nested in a `tests`
/// submodule) so `crate::signaling`'s tests can drive a `ClipboardSync`
/// end-to-end through `HostContext::build_clipboard` too.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct FakeClipboardBackend {
    state: Arc<std::sync::Mutex<FakeClipboardState>>,
}

#[cfg(test)]
#[derive(Default)]
struct FakeClipboardState {
    change_count: u64,
    text: Option<String>,
    image: Option<Vec<u8>>,
    files: Option<Vec<PathBuf>>,
    set_calls: Vec<String>,
    set_image_calls: Vec<Vec<u8>>,
}

#[cfg(test)]
impl FakeClipboardBackend {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Simulates the OS-side clipboard changing (as if another application
    /// copied something): bumps the change counter and sets the text a
    /// following `get_text` will return. `None` simulates a non-text copy.
    pub(crate) fn set_remote_change(&self, text: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        state.change_count += 1;
        state.text = text.map(str::to_string);
        state.image = None;
        state.files = None;
    }

    pub(crate) fn set_remote_image(&self, png: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.change_count += 1;
        state.text = None;
        state.image = Some(png.to_vec());
        state.files = None;
    }

    /// Simulates copying files in the file manager; `text` is the text
    /// flavor that accompanies it (Finder puts the file name there).
    pub(crate) fn set_remote_files(&self, files: &[&str], text: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        state.change_count += 1;
        state.text = text.map(str::to_string);
        state.image = None;
        state.files = Some(files.iter().map(PathBuf::from).collect());
    }

    /// Every `text` ever passed to `set_text`, in call order.
    pub(crate) fn set_calls(&self) -> Vec<String> {
        self.state.lock().unwrap().set_calls.clone()
    }

    pub(crate) fn set_image_calls(&self) -> Vec<Vec<u8>> {
        self.state.lock().unwrap().set_image_calls.clone()
    }
}

#[cfg(test)]
impl ClipboardBackend for FakeClipboardBackend {
    fn change_count(&mut self) -> u64 {
        self.state.lock().unwrap().change_count
    }

    fn get_text(&mut self) -> Option<String> {
        self.state.lock().unwrap().text.clone()
    }

    fn get_file_list(&mut self) -> Option<Vec<PathBuf>> {
        self.state.lock().unwrap().files.clone()
    }

    fn get_image(&mut self) -> Option<Vec<u8>> {
        self.state.lock().unwrap().image.clone()
    }

    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.files = None;
        state.image = None;
        state.set_calls.push(text.to_string());
        state.text = Some(text.to_string());
        // Real OSes bump their change counter on any write, including this
        // session's own -- `ClipboardSync::apply_remote` relies on exactly
        // this to avoid echoing its own write back as an incoming change.
        state.change_count += 1;
        Ok(())
    }

    fn set_image(&mut self, png: &[u8]) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.files = None;
        state.text = None;
        state.image = Some(png.to_vec());
        state.set_image_calls.push(png.to_vec());
        state.change_count += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_with(backend: FakeClipboardBackend) -> ClipboardSync {
        ClipboardSync::new(Box::new(backend))
    }

    #[test]
    fn starting_clipboard_content_is_never_sent() {
        let backend = FakeClipboardBackend::new();
        backend.set_remote_change(Some("already there before the session started"));
        // `new` reads only the counter that already reflects this change --
        // constructed *after* the change, exactly like a session starting
        // with something already on the clipboard.
        let mut sync = sync_with(backend);

        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn unchanged_counter_returns_none() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend);

        assert_eq!(sync.poll(), vec![]);
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn a_change_is_reported_exactly_once() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend.clone());
        // The change happens *after* construction -- see
        // `starting_clipboard_content_is_never_sent` for the "before" case.
        backend.set_remote_change(Some("hello"));

        assert_eq!(sync.poll(), vec![ClipboardEvent::Text("hello".to_string())]);
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn identical_text_is_not_reported_again() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend.clone());
        backend.set_remote_change(Some("same"));
        assert_eq!(sync.poll(), vec![ClipboardEvent::Text("same".to_string())]);

        // Counter changes again (e.g. re-copying the same selection) but the
        // text is identical to what was already sent.
        backend.set_remote_change(Some("same"));
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn oversized_text_is_skipped_on_poll() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend.clone());
        let huge = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        backend.set_remote_change(Some(&huge));

        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn non_text_clipboard_content_returns_none() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend.clone());
        backend.set_remote_change(None);

        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn apply_remote_writes_through_to_the_backend() {
        let backend = FakeClipboardBackend::new();
        let calls_handle = backend.clone();
        let mut sync = sync_with(backend);

        sync.apply_remote("from the client");

        assert_eq!(
            calls_handle.set_calls(),
            vec!["from the client".to_string()]
        );
    }

    #[test]
    fn apply_remote_does_not_echo_back_through_poll() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend);

        sync.apply_remote("from the client");

        // The backend's `set_text` bumped its own change counter (as a real
        // OS clipboard would); `apply_remote` must have re-synced against
        // that so this doesn't look like an incoming remote change.
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn apply_remote_skips_identical_text() {
        let backend = FakeClipboardBackend::new();
        let calls_handle = backend.clone();
        let mut sync = sync_with(backend);

        sync.apply_remote("same text");
        sync.apply_remote("same text");

        assert_eq!(calls_handle.set_calls(), vec!["same text".to_string()]);
    }

    #[test]
    fn apply_remote_skips_oversized_text() {
        let backend = FakeClipboardBackend::new();
        let calls_handle = backend.clone();
        let mut sync = sync_with(backend);
        let huge = "x".repeat(MAX_CLIPBOARD_BYTES + 1);

        sync.apply_remote(&huge);

        assert_eq!(calls_handle.set_calls(), Vec::<String>::new());
    }

    #[test]
    fn apply_remote_replaces_files_copied_after_the_same_text() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        sync.apply_remote("123");
        backend.set_remote_files(&["/tmp/a.pdf"], Some("a.pdf"));
        assert_eq!(sync.poll().len(), 1);

        sync.apply_remote("123");

        assert_eq!(
            backend.set_calls(),
            vec!["123".to_string(), "123".to_string()]
        );
        assert_eq!(backend.clone().get_file_list(), None);
    }

    #[test]
    fn apply_remote_replaces_a_change_poll_has_not_seen_yet() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        sync.apply_remote("123");
        // Files copied on the host, the watcher has not polled yet.
        backend.set_remote_files(&["/tmp/a.pdf"], Some("a.pdf"));

        sync.apply_remote("123");

        assert_eq!(
            backend.set_calls(),
            vec!["123".to_string(), "123".to_string()]
        );
        assert_eq!(backend.clone().get_file_list(), None);
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn apply_remote_replaces_non_text_copied_after_the_same_text() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend.clone());
        sync.apply_remote("123");
        backend.set_remote_change(None);
        assert_eq!(sync.poll(), vec![]);

        sync.apply_remote("123");

        assert_eq!(
            backend.set_calls(),
            vec!["123".to_string(), "123".to_string()]
        );
    }

    fn files_sync(backend: FakeClipboardBackend) -> ClipboardSync {
        let mut sync = sync_with(backend);
        sync.set_files_enabled(true);
        sync
    }

    #[test]
    fn copied_files_replace_the_text_of_the_same_change() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        backend.set_remote_files(&["/tmp/a.txt", "/tmp/b.txt"], Some("a.txt"));

        assert_eq!(
            sync.poll(),
            vec![ClipboardEvent::Files(vec![
                PathBuf::from("/tmp/a.txt"),
                PathBuf::from("/tmp/b.txt")
            ])]
        );
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn files_are_reported_as_text_when_files_are_disabled() {
        let backend = FakeClipboardBackend::new();
        let mut sync = sync_with(backend.clone());
        backend.set_remote_files(&["/tmp/a.txt"], Some("a.txt"));

        assert_eq!(sync.poll(), vec![ClipboardEvent::Text("a.txt".to_string())]);
    }

    #[test]
    fn text_after_files_reports_no_files_and_the_text() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        backend.set_remote_files(&["/tmp/a.txt"], None);
        assert_eq!(sync.poll().len(), 1);

        backend.set_remote_change(Some("plain"));
        assert_eq!(
            sync.poll(),
            vec![
                ClipboardEvent::NoFiles,
                ClipboardEvent::Text("plain".to_string())
            ]
        );
        // Only reported once.
        backend.set_remote_change(Some("other"));
        assert_eq!(sync.poll(), vec![ClipboardEvent::Text("other".to_string())]);
    }

    #[test]
    fn non_text_copy_after_files_reports_no_files() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        backend.set_remote_files(&["/tmp/a.txt"], None);
        assert_eq!(sync.poll().len(), 1);

        backend.set_remote_change(None);
        assert_eq!(sync.poll(), vec![ClipboardEvent::NoFiles]);
    }

    #[test]
    fn same_text_after_a_file_copy_is_sent() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        backend.set_remote_change(Some("a.txt"));
        assert_eq!(sync.poll().len(), 1);
        backend.set_remote_files(&["/tmp/a.txt"], Some("a.txt"));
        assert_eq!(sync.poll().len(), 1);
        backend.set_remote_change(Some("a.txt"));
        assert_eq!(
            sync.poll(),
            vec![
                ClipboardEvent::NoFiles,
                ClipboardEvent::Text("a.txt".to_string())
            ]
        );
    }

    #[test]
    fn apply_remote_after_files_reports_no_files_once() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        backend.set_remote_files(&["/tmp/a.txt"], None);
        assert_eq!(sync.poll().len(), 1);

        sync.apply_remote("x");
        assert_eq!(sync.poll(), vec![ClipboardEvent::NoFiles]);
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn apply_remote_without_files_reports_nothing() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());

        sync.apply_remote("x");
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn apply_remote_then_host_text_reports_a_single_no_files() {
        let backend = FakeClipboardBackend::new();
        let mut sync = files_sync(backend.clone());
        backend.set_remote_files(&["/tmp/a.txt"], None);
        assert_eq!(sync.poll().len(), 1);

        sync.apply_remote("x");
        backend.set_remote_change(Some("host"));
        assert_eq!(
            sync.poll(),
            vec![
                ClipboardEvent::NoFiles,
                ClipboardEvent::Text("host".to_string())
            ]
        );
        assert_eq!(sync.poll(), vec![]);
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn host_image_is_reported_once_without_its_text_flavor() {
        let backend = FakeClipboardBackend::new();
        let mut sync = ClipboardSync::new(Box::new(backend.clone()));
        backend.set_remote_image(b"png-one");
        assert_eq!(
            sync.poll(),
            vec![ClipboardEvent::Image(b"png-one".to_vec())]
        );
        backend.set_remote_image(b"png-one");
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn applied_image_does_not_echo_and_is_deduplicated() {
        let backend = FakeClipboardBackend::new();
        let mut sync = ClipboardSync::new(Box::new(backend.clone()));
        sync.apply_remote_image(b"png-two");
        sync.apply_remote_image(b"png-two");
        assert_eq!(backend.set_image_calls(), vec![b"png-two".to_vec()]);
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn oversized_host_image_is_skipped() {
        let backend = FakeClipboardBackend::new();
        let mut sync = ClipboardSync::new(Box::new(backend.clone()));
        backend.set_remote_image(&vec![0; MAX_CLIPBOARD_IMAGE_BYTES + 1]);
        assert_eq!(sync.poll(), vec![]);
    }

    #[test]
    fn chunked_image_round_trip_accepts_multiple_chunks() {
        let png: Vec<u8> = (0..(CLIPBOARD_IMAGE_CHUNK_BYTES * 2 + 17))
            .map(|n| (n % 251) as u8)
            .collect();
        let mut incoming = IncomingClipboardImage::new(3, png.len() as u32).unwrap();
        for chunk in png.chunks(CLIPBOARD_IMAGE_CHUNK_BYTES) {
            use base64::Engine as _;
            assert!(incoming.push_base64(&base64::engine::general_purpose::STANDARD.encode(chunk)));
        }
        assert_eq!(incoming.finish(), Some(png));
    }

    #[test]
    fn chunked_image_rejects_bad_base64_overflow_and_short_end() {
        assert!(IncomingClipboardImage::new(1, 0).is_none());
        assert!(IncomingClipboardImage::new(1, MAX_CLIPBOARD_IMAGE_BYTES as u32 + 1).is_none());
        let mut incoming = IncomingClipboardImage::new(1, 10).unwrap();
        assert!(!incoming.push_base64("not base64"));
        assert!(!incoming.push_base64("MDAwMDAwMDAwMDA="));
        assert!(incoming.finish().is_none());
    }
}
