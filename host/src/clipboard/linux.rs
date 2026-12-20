use std::borrow::Cow;
use std::path::PathBuf;

use image::ImageEncoder as _;
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{Atom, ConnectionExt as _};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::ClipboardBackend;

pub struct LinuxClipboardBackend {
    clipboard: arboard::Clipboard,
    connection: RustConnection,
    selection: Atom,
    count: u64,
}

impl LinuxClipboardBackend {
    pub fn new() -> anyhow::Result<Self> {
        let clipboard = arboard::Clipboard::new()?;
        let (connection, screen_num) = RustConnection::connect(None)?;
        let screen = &connection.setup().roots[screen_num];
        let selection = connection.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
        connection.xfixes_query_version(1, 1)?.reply()?;
        connection.xfixes_select_selection_input(
            screen.root,
            selection,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?;
        connection.flush()?;
        Ok(Self {
            clipboard,
            connection,
            selection,
            count: 0,
        })
    }

    fn wait_for_own_change(&mut self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        loop {
            let Some(event) = self.connection.poll_for_event().ok().flatten() else {
                if std::time::Instant::now() >= deadline {
                    tracing::debug!("timed out waiting for own XFIXES clipboard event");
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            };
            if matches!(event, Event::XfixesSelectionNotify(event) if event.selection == self.selection)
            {
                self.count = self.count.wrapping_add(1);
                return;
            }
        }
    }
}

impl ClipboardBackend for LinuxClipboardBackend {
    fn change_count(&mut self) -> u64 {
        loop {
            match self.connection.poll_for_event() {
                Ok(Some(Event::XfixesSelectionNotify(event)))
                    if event.selection == self.selection =>
                {
                    self.count = self.count.wrapping_add(1);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(%err, "failed to poll XFIXES clipboard events");
                    break;
                }
            }
        }
        self.count
    }

    fn get_text(&mut self) -> Option<String> {
        match self.clipboard.get_text() {
            Ok(text) => Some(text),
            Err(arboard::Error::ContentNotAvailable) => None,
            Err(err) => {
                tracing::warn!(%err, "failed to read clipboard text");
                None
            }
        }
    }

    fn get_file_list(&mut self) -> Option<Vec<PathBuf>> {
        match self.clipboard.get().file_list() {
            Ok(list) if list.is_empty() => None,
            Ok(list) => Some(list),
            Err(arboard::Error::ContentNotAvailable) => None,
            Err(err) => {
                tracing::warn!(%err, "failed to read clipboard text/uri-list");
                None
            }
        }
    }

    fn get_image(&mut self) -> Option<Vec<u8>> {
        let image = match self.clipboard.get_image() {
            Ok(image) => image,
            Err(arboard::Error::ContentNotAvailable) => return None,
            Err(err) => {
                tracing::warn!(%err, "failed to read clipboard image");
                return None;
            }
        };
        if image.width == 0 || image.height == 0 || image.bytes.is_empty() {
            return None;
        }
        let mut png = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut png);
        match encoder.write_image(
            &image.bytes,
            image.width as u32,
            image.height as u32,
            image::ExtendedColorType::Rgba8,
        ) {
            Ok(()) => Some(png),
            Err(err) => {
                tracing::warn!(%err, "failed to encode clipboard image as PNG");
                None
            }
        }
    }

    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.clipboard.set_text(text)?;
        self.wait_for_own_change();
        Ok(())
    }

    fn set_image(&mut self, png: &[u8]) -> anyhow::Result<()> {
        let mut reader = image::ImageReader::new(std::io::Cursor::new(png));
        reader.set_format(image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        let decoded = reader.decode()?.to_rgba8();
        let (width, height) = decoded.dimensions();
        self.clipboard.set_image(arboard::ImageData {
            width: width as usize,
            height: height as usize,
            bytes: Cow::Owned(decoded.into_raw()),
        })?;
        self.wait_for_own_change();
        Ok(())
    }
}
