use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::damage;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Screen, Visualtype};
use x11rb::rust_connection::RustConnection;

use super::{CaptureError, DisplayInfo, FramePacer, FrameSource, RawFrame};

const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const GEOMETRY_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy)]
struct DisplayGeometry {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

pub struct X11Source {
    conn: RustConnection,
    screen: Screen,
    visual: Visualtype,
    display_id: u32,
    damage: damage::Damage,
    origin: (i16, i16),
    width: u32,
    height: u32,
    needs_frame: bool,
    last_geometry_poll: Instant,
    pacer: FramePacer,
    fps_hint: Option<Arc<AtomicU32>>,
    configured_fps: u32,
    current_fps: u32,
    stop: Arc<AtomicBool>,
}

impl X11Source {
    pub fn new(display_id: Option<u32>, fps: u32) -> Result<Self, CaptureError> {
        let (conn, screen_num) = connect()?;
        let screen = conn.setup().roots[screen_num].clone();
        let visual = root_visual(&screen)?;
        let displays = query_displays(&conn, &screen)?;
        let display = match display_id {
            Some(id) => displays
                .iter()
                .find(|display| display.id == id)
                .ok_or_else(|| CaptureError::Backend(format!("display {id} not found")))?,
            None => super::default_display(&displays)
                .ok_or_else(|| CaptureError::Backend("no capturable display found".into()))?,
        };
        let geometry = display_geometry(&conn, &screen, display.id)?;
        let width = u32::from(even(geometry.width));
        let height = u32::from(even(geometry.height));
        damage::query_version(&conn, 1, 1)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        let damage = conn.generate_id().map_err(backend)?;
        damage::create(&conn, damage, screen.root, damage::ReportLevel::NON_EMPTY)
            .map_err(backend)?
            .check()
            .map_err(backend)?;
        Ok(Self {
            conn,
            screen,
            visual,
            display_id: display.id,
            damage,
            origin: (geometry.x, geometry.y),
            width,
            height,
            needs_frame: true,
            last_geometry_poll: Instant::now(),
            pacer: FramePacer::new(fps),
            fps_hint: None,
            configured_fps: fps.max(1),
            current_fps: fps.max(1),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    fn geometry(&self) -> Result<DisplayGeometry, CaptureError> {
        display_geometry(&self.conn, &self.screen, self.display_id)
    }
}

impl FrameSource for X11Source {
    fn next_frame(&mut self) -> Result<RawFrame, CaptureError> {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(CaptureError::Stopped);
            }

            let now = Instant::now();
            if now.duration_since(self.last_geometry_poll) >= GEOMETRY_POLL_INTERVAL {
                let geometry = self.geometry()?;
                let size = (
                    u32::from(even(geometry.width)),
                    u32::from(even(geometry.height)),
                );
                if size != (self.width, self.height) || (geometry.x, geometry.y) != self.origin {
                    self.width = size.0;
                    self.height = size.1;
                    self.origin = (geometry.x, geometry.y);
                    self.needs_frame = true;
                }
                self.last_geometry_poll = now;
            }

            let mut damaged = false;
            while let Some(event) = self.conn.poll_for_event().map_err(backend)? {
                if matches!(event, x11rb::protocol::Event::DamageNotify(_)) {
                    damaged = true;
                }
            }
            if damaged {
                damage::subtract(&self.conn, self.damage, 0u32, 0u32)
                    .map_err(backend)?
                    .check()
                    .map_err(backend)?;
            }
            if !self.needs_frame && !damaged {
                std::thread::sleep(EVENT_POLL_INTERVAL);
                continue;
            }

            if let Some(hint) = &self.fps_hint {
                let effective = hint.load(Ordering::Acquire).min(self.configured_fps).max(1);
                if effective != self.current_fps {
                    self.pacer.set_fps(effective);
                    self.current_fps = effective;
                }
            }
            self.pacer.wait();
            if self.stop.load(Ordering::Acquire) {
                return Err(CaptureError::Stopped);
            }

            let frame = capture_frame(&self.conn, &self.screen, self.visual, self.display_id)?;
            self.needs_frame = false;
            self.last_geometry_poll = Instant::now();
            return Ok(frame);
        }
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn stop_signal(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.stop))
    }

    fn follow_fps(&mut self, fps: Arc<AtomicU32>) {
        self.fps_hint = Some(fps);
    }
}

impl Drop for X11Source {
    fn drop(&mut self) {
        let result = damage::destroy(&self.conn, self.damage)
            .map_err(backend)
            .and_then(|cookie| cookie.check().map_err(backend));
        if let Err(err) = result {
            tracing::debug!(error = %err, "X11 damage object was already destroyed");
        }
    }
}

pub fn list_displays() -> Result<Vec<DisplayInfo>, CaptureError> {
    let (conn, screen_num) = connect()?;
    query_displays(&conn, &conn.setup().roots[screen_num].clone())
}

fn connect() -> Result<(RustConnection, usize), CaptureError> {
    RustConnection::connect(None)
        .map_err(|err| CaptureError::Backend(format!("X11 connection failed: {err}")))
}

fn backend(err: impl std::fmt::Display) -> CaptureError {
    CaptureError::Backend(format!("X11: {err}"))
}

fn root_visual(screen: &Screen) -> Result<Visualtype, CaptureError> {
    screen
        .allowed_depths
        .iter()
        .flat_map(|depth| &depth.visuals)
        .find(|visual| visual.visual_id == screen.root_visual)
        .copied()
        .ok_or_else(|| CaptureError::Backend("X11 root visual not found".into()))
}

fn query_displays(
    conn: &RustConnection,
    screen: &Screen,
) -> Result<Vec<DisplayInfo>, CaptureError> {
    let resources = conn
        .randr_get_screen_resources_current(screen.root)
        .map_err(backend)?
        .reply()
        .map_err(backend)?;
    let primary = conn
        .randr_get_output_primary(screen.root)
        .map_err(backend)?
        .reply()
        .map_err(backend)?
        .output;
    let mut displays = Vec::new();
    for &crtc in &resources.crtcs {
        let info = conn
            .randr_get_crtc_info(crtc, resources.config_timestamp)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        if info.width == 0 || info.height == 0 {
            continue;
        }
        let output = info.outputs.first().copied();
        let title = output
            .and_then(|id| {
                conn.randr_get_output_info(id, resources.config_timestamp)
                    .ok()?
                    .reply()
                    .ok()
            })
            .map(|info| String::from_utf8_lossy(&info.name).into_owned())
            .unwrap_or_else(|| format!("X11 {crtc}"));
        displays.push(DisplayInfo {
            id: crtc,
            title,
            x: i32::from(info.x),
            y: i32::from(info.y),
            width: u32::from(info.width),
            height: u32::from(info.height),
            primary: output == Some(primary),
        });
    }
    if displays.is_empty() {
        displays.push(DisplayInfo {
            id: 0,
            title: "X11 root".into(),
            x: 0,
            y: 0,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
            primary: true,
        });
    }
    Ok(displays)
}

fn display_geometry(
    conn: &RustConnection,
    screen: &Screen,
    display_id: u32,
) -> Result<DisplayGeometry, CaptureError> {
    if display_id == 0 {
        let geometry = conn
            .get_geometry(screen.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        return Ok(DisplayGeometry {
            x: 0,
            y: 0,
            width: geometry.width,
            height: geometry.height,
        });
    }
    let resources = conn
        .randr_get_screen_resources_current(screen.root)
        .map_err(backend)?
        .reply()
        .map_err(backend)?;
    let info = conn
        .randr_get_crtc_info(display_id, resources.config_timestamp)
        .map_err(backend)?
        .reply()
        .map_err(backend)?;
    if info.width == 0 || info.height == 0 {
        return Err(CaptureError::Backend(format!(
            "display {display_id} not found"
        )));
    }
    Ok(DisplayGeometry {
        x: info.x,
        y: info.y,
        width: info.width,
        height: info.height,
    })
}

fn even(value: u16) -> u16 {
    value - value % 2
}

fn capture_frame(
    conn: &RustConnection,
    screen: &Screen,
    visual: Visualtype,
    display_id: u32,
) -> Result<RawFrame, CaptureError> {
    let geometry = display_geometry(conn, screen, display_id)?;
    let width = even(geometry.width);
    let height = even(geometry.height);
    let ts = Instant::now();
    let image = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            screen.root,
            geometry.x,
            geometry.y,
            width,
            height,
            u32::MAX,
        )
        .map_err(backend)?
        .reply()
        .map_err(backend)?;
    let format = conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|format| format.depth == image.depth)
        .ok_or_else(|| CaptureError::Backend(format!("X11 depth {} unsupported", image.depth)))?;
    convert_bgra(
        &image.data,
        width,
        height,
        format.bits_per_pixel,
        conn.setup().image_byte_order,
        visual,
        ts,
    )
}

fn convert_bgra(
    data: &[u8],
    width: u16,
    height: u16,
    bits_per_pixel: u8,
    byte_order: ImageOrder,
    visual: Visualtype,
    ts: Instant,
) -> Result<RawFrame, CaptureError> {
    if width == 0 || height == 0 || !bits_per_pixel.is_multiple_of(8) {
        return Err(CaptureError::Backend(
            "X11 returned an invalid frame".into(),
        ));
    }
    let bytes_per_pixel = usize::from(bits_per_pixel / 8);
    if !matches!(bytes_per_pixel, 3 | 4) {
        return Err(CaptureError::Backend(format!(
            "X11 bits_per_pixel={bits_per_pixel} unsupported"
        )));
    }
    if visual.red_mask == 0 || visual.green_mask == 0 || visual.blue_mask == 0 {
        return Err(CaptureError::Backend("X11 visual has no RGB masks".into()));
    }
    let row_bytes = usize::from(width) * bytes_per_pixel;
    if !data.len().is_multiple_of(usize::from(height)) {
        return Err(CaptureError::Backend("X11 frame has a partial row".into()));
    }
    let source_stride = data.len() / usize::from(height);
    if source_stride < row_bytes {
        return Err(CaptureError::Backend(
            "X11 frame stride is too small".into(),
        ));
    }
    let mut bgra = vec![0; usize::from(width) * usize::from(height) * 4];
    let little_endian = byte_order == ImageOrder::LSB_FIRST;
    for y in 0..usize::from(height) {
        for x in 0..usize::from(width) {
            let source = y * source_stride + x * bytes_per_pixel;
            let pixel = if little_endian {
                u32::from_le_bytes([
                    data[source],
                    data[source + 1],
                    data[source + 2],
                    if bytes_per_pixel == 4 {
                        data[source + 3]
                    } else {
                        0
                    },
                ])
            } else {
                u32::from_be_bytes([
                    if bytes_per_pixel == 4 {
                        data[source]
                    } else {
                        0
                    },
                    data[source + bytes_per_pixel - 3],
                    data[source + bytes_per_pixel - 2],
                    data[source + bytes_per_pixel - 1],
                ])
            };
            let target = (y * usize::from(width) + x) * 4;
            bgra[target] = channel(pixel, visual.blue_mask);
            bgra[target + 1] = channel(pixel, visual.green_mask);
            bgra[target + 2] = channel(pixel, visual.red_mask);
            bgra[target + 3] = 255;
        }
    }
    Ok(RawFrame::Bgra {
        width: u32::from(width),
        height: u32::from(height),
        data: bgra,
        stride: usize::from(width) * 4,
        ts,
    })
}

fn channel(pixel: u32, mask: u32) -> u8 {
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    (((pixel & mask) >> shift) * 255 / max) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::VisualClass;

    fn visual() -> Visualtype {
        Visualtype {
            visual_id: 1,
            class: VisualClass::TRUE_COLOR,
            bits_per_rgb_value: 8,
            colormap_entries: 256,
            red_mask: 0xff0000,
            green_mask: 0x00ff00,
            blue_mask: 0x0000ff,
        }
    }

    fn converted(data: &[u8], bits: u8, order: ImageOrder) -> RawFrame {
        convert_bgra(data, 1, 1, bits, order, visual(), Instant::now()).unwrap()
    }

    #[test]
    fn converts_little_endian_32_bit_to_bgra() {
        let RawFrame::Bgra { data, .. } =
            converted(&[0x33, 0x22, 0x11, 0], 32, ImageOrder::LSB_FIRST)
        else {
            panic!("expected BGRA");
        };
        assert_eq!(data, [0x33, 0x22, 0x11, 255]);
    }

    #[test]
    fn converts_little_endian_24_bit_to_bgra() {
        let RawFrame::Bgra { data, .. } = converted(&[0x33, 0x22, 0x11], 24, ImageOrder::LSB_FIRST)
        else {
            panic!("expected BGRA");
        };
        assert_eq!(data, [0x33, 0x22, 0x11, 255]);
    }

    #[test]
    fn converts_big_endian_32_bit_to_bgra() {
        let RawFrame::Bgra { data, .. } =
            converted(&[0, 0x11, 0x22, 0x33], 32, ImageOrder::MSB_FIRST)
        else {
            panic!("expected BGRA");
        };
        assert_eq!(data, [0x33, 0x22, 0x11, 255]);
    }

    #[test]
    fn converts_big_endian_24_bit_to_bgra() {
        let RawFrame::Bgra { data, .. } = converted(&[0x11, 0x22, 0x33], 24, ImageOrder::MSB_FIRST)
        else {
            panic!("expected BGRA");
        };
        assert_eq!(data, [0x33, 0x22, 0x11, 255]);
    }

    #[test]
    fn honors_source_stride() {
        let frame = convert_bgra(
            &[1, 2, 3, 99, 4, 5, 6, 99],
            1,
            2,
            24,
            ImageOrder::LSB_FIRST,
            visual(),
            Instant::now(),
        )
        .unwrap();
        let RawFrame::Bgra { data, .. } = frame else {
            panic!("expected BGRA");
        };
        assert_eq!(data, [1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn rejects_short_stride() {
        assert!(convert_bgra(
            &[0; 3],
            2,
            1,
            24,
            ImageOrder::LSB_FIRST,
            visual(),
            Instant::now(),
        )
        .is_err());
    }
}
