use x11rb::connection::Connection;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use super::{CursorImage, CursorSource, CursorState, PositionSource};

#[derive(Default)]
pub struct X11CursorSource {
    connection: Option<RustConnection>,
}

impl X11CursorSource {
    pub fn new() -> Self {
        Self::default()
    }

    fn connection(&mut self) -> Option<&RustConnection> {
        if self.connection.is_none() {
            match RustConnection::connect(None) {
                Ok((connection, _)) => {
                    if let Err(err) = connection.xfixes_query_version(5, 0) {
                        tracing::debug!(%err, "failed to request XFIXES cursor version");
                    }
                    self.connection = Some(connection);
                }
                Err(err) => {
                    tracing::debug!(%err, "failed to connect to X11 for cursor shape");
                    return None;
                }
            }
        }
        self.connection.as_ref()
    }
}

impl CursorSource for X11CursorSource {
    fn current(&mut self) -> Option<CursorState> {
        let reply = self
            .connection()?
            .xfixes_get_cursor_image()
            .ok()?
            .reply()
            .ok()?;
        if reply.width == 0 || reply.height == 0 {
            return Some(CursorState::Hidden);
        }
        let expected = usize::from(reply.width) * usize::from(reply.height);
        if reply.cursor_image.len() != expected {
            tracing::debug!(
                width = reply.width,
                height = reply.height,
                pixels = reply.cursor_image.len(),
                "invalid XFIXES cursor image"
            );
            return None;
        }
        let mut rgba = Vec::with_capacity(expected * 4);
        for pixel in reply.cursor_image {
            rgba.extend_from_slice(&argb_to_rgba(pixel));
        }
        Some(CursorState::Shape(CursorImage {
            width: u32::from(reply.width),
            height: u32::from(reply.height),
            hotspot_x: f64::from(reply.xhot),
            hotspot_y: f64::from(reply.yhot),
            scale: 1.0,
            rgba,
        }))
    }
}

fn argb_to_rgba(pixel: u32) -> [u8; 4] {
    let alpha = (pixel >> 24) as u8;
    if alpha == 0 {
        return [0, 0, 0, 0];
    }
    let channel = |shift: u32| {
        let value = (pixel >> shift) & 0xff;
        ((value * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8
    };
    [channel(16), channel(8), channel(0), alpha]
}

#[derive(Default)]
pub struct X11PositionSource {
    connection: Option<RustConnection>,
}

impl X11PositionSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PositionSource for X11PositionSource {
    fn position(&mut self) -> Option<(i32, i32)> {
        if self.connection.is_none() {
            self.connection = match RustConnection::connect(None) {
                Ok((connection, _)) => Some(connection),
                Err(err) => {
                    tracing::debug!(%err, "failed to connect to X11 for cursor position");
                    return None;
                }
            };
        }
        let connection = self.connection.as_ref()?;
        let screen = connection.setup().roots.first()?;
        let reply = connection.query_pointer(screen.root).ok()?.reply().ok()?;
        Some((i32::from(reply.root_x), i32::from(reply.root_y)))
    }
}

#[cfg(test)]
mod tests {
    use super::argb_to_rgba;

    #[test]
    fn xfixes_premultiplied_argb_becomes_straight_rgba() {
        assert_eq!(argb_to_rgba(0x80ff_0000), [255, 0, 0, 128]);
        assert_eq!(argb_to_rgba(0x8080_8080), [255, 255, 255, 128]);
        assert_eq!(argb_to_rgba(0xff12_3456), [0x12, 0x34, 0x56, 255]);
        assert_eq!(argb_to_rgba(0x0012_3456), [0, 0, 0, 0]);
    }
}
