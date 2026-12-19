#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{bail, Context, Result};
    use clap::Parser;
    use rcdesk_host::capture::RawFrame;
    use x11rb::connection::Connection;
    use x11rb::protocol::damage;
    use x11rb::protocol::xfixes::ConnectionExt as _;
    use x11rb::protocol::xproto::{
        ConnectionExt as _, ImageFormat, ImageOrder, Screen, Visualtype,
    };
    use x11rb::rust_connection::RustConnection;

    #[derive(Parser)]
    struct Args {
        #[arg(long, default_value_t = 120)]
        frames: usize,
        #[arg(long)]
        output: Option<PathBuf>,
    }

    struct CaptureSample {
        frame: RawFrame,
        get_image: Duration,
        convert: Duration,
        source_stride: usize,
        bits_per_pixel: u8,
    }

    struct Stats {
        samples: Vec<Duration>,
    }

    impl Stats {
        fn new() -> Self {
            Self {
                samples: Vec::new(),
            }
        }

        fn push(&mut self, value: Duration) {
            self.samples.push(value);
        }

        fn print(&mut self, name: &str) {
            self.samples.sort_unstable();
            let total: Duration = self.samples.iter().sum();
            let avg = total.div_f64(self.samples.len() as f64);
            let p95 = self.samples[(self.samples.len() * 95 / 100).saturating_sub(1)];
            let max = self.samples.last().copied().unwrap_or_default();
            println!(
                "{name}: avg_ms={:.3} p95_ms={:.3} max_ms={:.3}",
                avg.as_secs_f64() * 1000.0,
                p95.as_secs_f64() * 1000.0,
                max.as_secs_f64() * 1000.0
            );
        }
    }

    fn capture(
        conn: &RustConnection,
        screen: &Screen,
        visual: Visualtype,
    ) -> Result<CaptureSample> {
        let geometry = conn.get_geometry(screen.root)?.reply()?;
        let width = geometry.width;
        let height = geometry.height;
        let setup = conn.setup();
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == geometry.depth)
            .with_context(|| format!("no pixmap format for depth {}", geometry.depth))?;
        let bytes_per_pixel = usize::from(format.bits_per_pixel / 8);
        if !matches!(bytes_per_pixel, 3 | 4) {
            bail!("unsupported bits_per_pixel={}", format.bits_per_pixel);
        }

        let started = Instant::now();
        let image = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                screen.root,
                0,
                0,
                width,
                height,
                u32::MAX,
            )?
            .reply()?;
        let get_image = started.elapsed();
        let source_stride = image.data.len() / usize::from(height);
        if source_stride * usize::from(height) != image.data.len()
            || source_stride < usize::from(width) * bytes_per_pixel
        {
            bail!(
                "invalid image layout: bytes={} width={width} height={height}",
                image.data.len()
            );
        }

        let convert_started = Instant::now();
        let mut bgra = vec![0; usize::from(width) * usize::from(height) * 4];
        let little_endian = setup.image_byte_order == ImageOrder::LSB_FIRST;
        for y in 0..usize::from(height) {
            for x in 0..usize::from(width) {
                let source = y * source_stride + x * bytes_per_pixel;
                let pixel = if little_endian {
                    u32::from_le_bytes([
                        image.data[source],
                        image.data[source + 1],
                        image.data[source + 2],
                        if bytes_per_pixel == 4 {
                            image.data[source + 3]
                        } else {
                            0
                        },
                    ])
                } else {
                    u32::from_be_bytes([
                        if bytes_per_pixel == 4 {
                            image.data[source]
                        } else {
                            0
                        },
                        image.data[source + bytes_per_pixel - 3],
                        image.data[source + bytes_per_pixel - 2],
                        image.data[source + bytes_per_pixel - 1],
                    ])
                };
                let target = (y * usize::from(width) + x) * 4;
                bgra[target] = channel(pixel, visual.blue_mask);
                bgra[target + 1] = channel(pixel, visual.green_mask);
                bgra[target + 2] = channel(pixel, visual.red_mask);
                bgra[target + 3] = 255;
            }
        }

        Ok(CaptureSample {
            frame: RawFrame::Bgra {
                width: u32::from(width),
                height: u32::from(height),
                data: bgra,
                stride: usize::from(width) * 4,
                ts: started,
            },
            get_image,
            convert: convert_started.elapsed(),
            source_stride,
            bits_per_pixel: format.bits_per_pixel,
        })
    }

    fn channel(pixel: u32, mask: u32) -> u8 {
        let shift = mask.trailing_zeros();
        let max = mask >> shift;
        (((pixel & mask) >> shift) * 255 / max) as u8
    }

    fn write_ppm(path: &PathBuf, frame: &RawFrame) -> Result<()> {
        let RawFrame::Bgra {
            width,
            height,
            data,
            stride,
            ..
        } = frame
        else {
            bail!("expected BGRA")
        };
        let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
        for row in data.chunks(*stride).take(*height as usize) {
            for pixel in row.as_chunks::<4>().0.iter().take(*width as usize) {
                ppm.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
            }
        }
        std::fs::write(path, ppm).with_context(|| format!("write {}", path.display()))
    }

    fn connect() -> Result<(RustConnection, usize)> {
        let (conn, screen_num) = RustConnection::connect(None).context("connect to X11")?;
        Ok((conn, screen_num))
    }

    fn visual(screen: &Screen) -> Result<Visualtype> {
        screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|candidate| candidate.visual_id == screen.root_visual)
            .copied()
            .context("root visual not found")
    }

    pub fn run() -> Result<()> {
        let args = Args::parse();
        let (conn, screen_num) = connect()?;
        let screen = conn.setup().roots[screen_num].clone();
        let root_visual = visual(&screen)?;
        let damage_version = damage::query_version(&conn, 1, 1)?.reply()?;
        let xfixes_version = conn.xfixes_query_version(5, 0)?.reply()?;
        println!(
            "display={}x{} depth={} visual={:#x} masks={:#x}/{:#x}/{:#x} damage={}.{} xfixes={}.{}",
            screen.width_in_pixels,
            screen.height_in_pixels,
            screen.root_depth,
            screen.root_visual,
            root_visual.red_mask,
            root_visual.green_mask,
            root_visual.blue_mask,
            damage_version.major_version,
            damage_version.minor_version,
            xfixes_version.major_version,
            xfixes_version.minor_version
        );

        let mut get_image_stats = Stats::new();
        let mut convert_stats = Stats::new();
        let mut total_stats = Stats::new();
        let mut first_frame = None;
        let mut last_size = None;
        for index in 0..args.frames {
            let started = Instant::now();
            let sample = capture(&conn, &screen, root_visual)?;
            get_image_stats.push(sample.get_image);
            convert_stats.push(sample.convert);
            total_stats.push(started.elapsed());
            let size = (sample.frame_width(), sample.frame_height());
            if last_size.is_some_and(|previous| previous != size) {
                println!("resize={}x{} frame_index={index}", size.0, size.1);
            }
            last_size = Some(size);
            if index == 0 {
                println!(
                    "frame={}x{} source_stride={} bits_per_pixel={} bgra_bytes={}",
                    sample.frame_width(),
                    sample.frame_height(),
                    sample.source_stride,
                    sample.bits_per_pixel,
                    sample.frame_bytes()
                );
                first_frame = Some(sample.frame);
            }
        }
        get_image_stats.print("get_image");
        convert_stats.print("bgra_convert");
        total_stats.print("capture_total");
        println!(
            "burst_fps={:.1}",
            args.frames as f64 / total_stats.samples.iter().sum::<Duration>().as_secs_f64()
        );
        if let (Some(path), Some(frame)) = (&args.output, &first_frame) {
            write_ppm(path, frame)?;
            println!("first_frame={}", path.display());
        }

        let cursor = conn.xfixes_get_cursor_image()?.reply()?;
        println!(
            "cursor={}x{} position={}x{} hotspot={}x{} pixels={}",
            cursor.width,
            cursor.height,
            cursor.x,
            cursor.y,
            cursor.xhot,
            cursor.yhot,
            cursor.cursor_image.len()
        );

        let damage_id = conn.generate_id()?;
        damage::create(
            &conn,
            damage_id,
            screen.root,
            damage::ReportLevel::NON_EMPTY,
        )?
        .check()?;
        while conn.poll_for_event()?.is_some() {}
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let waiter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            stop_writer.store(true, Ordering::Release);
        });
        let stop_started = Instant::now();
        while !stop.load(Ordering::Acquire) {
            while conn.poll_for_event()?.is_some() {}
            std::thread::sleep(Duration::from_millis(5));
        }
        let stop_elapsed = stop_started.elapsed();
        waiter.join().unwrap();
        damage::destroy(&conn, damage_id)?.check()?;
        println!(
            "stop_wait_elapsed_ms={:.3}",
            stop_elapsed.as_secs_f64() * 1000.0
        );

        for attempt in 1..=3 {
            let (restarted, restarted_screen_num) = connect()?;
            let restarted_screen = restarted.setup().roots[restarted_screen_num].clone();
            let restarted_visual = visual(&restarted_screen)?;
            let sample = capture(&restarted, &restarted_screen, restarted_visual)?;
            println!(
                "restart={attempt} frame={}x{} capture_ms={:.3}",
                sample.frame_width(),
                sample.frame_height(),
                sample.get_image.as_secs_f64() * 1000.0
            );
        }
        Ok(())
    }

    trait FrameInfo {
        fn frame_width(&self) -> u32;
        fn frame_height(&self) -> u32;
        fn frame_bytes(&self) -> usize;
    }

    impl FrameInfo for CaptureSample {
        fn frame_width(&self) -> u32 {
            self.frame.ts();
            match &self.frame {
                RawFrame::Bgra { width, .. } => *width,
                _ => 0,
            }
        }

        fn frame_height(&self) -> u32 {
            match &self.frame {
                RawFrame::Bgra { height, .. } => *height,
                _ => 0,
            }
        }

        fn frame_bytes(&self) -> usize {
            match &self.frame {
                RawFrame::Bgra { data, .. } => data.len(),
                _ => 0,
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("x11_capture_spike requires Linux and DISPLAY");
}
