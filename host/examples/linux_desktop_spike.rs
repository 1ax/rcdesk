#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use rcdesk_host::clipboard::{linux::LinuxClipboardBackend, ClipboardBackend};
    use rcdesk_host::cursor::{
        linux::{X11CursorSource, X11PositionSource},
        CursorSource, PositionSource,
    };
    use std::time::Duration;

    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("cursor") => {
            println!("position={:?}", X11PositionSource::new().position());
            match X11CursorSource::new().current() {
                Some(rcdesk_host::cursor::CursorState::Shape(image)) => println!(
                    "shape={}x{} hotspot={}x{} rgba={}",
                    image.width,
                    image.height,
                    image.hotspot_x,
                    image.hotspot_y,
                    image.rgba.len()
                ),
                other => println!("shape={other:?}"),
            }
        }
        Some("text") => {
            let text = args
                .next()
                .unwrap_or_else(|| "Linux clipboard Привет".into());
            let mut clipboard = LinuxClipboardBackend::new()?;
            clipboard.set_text(&text)?;
            std::thread::sleep(Duration::from_secs(2));
            println!(
                "text_len={}",
                clipboard.get_text().map(|t| t.len()).unwrap_or(0)
            );
        }
        Some("image") => {
            let path = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("image path required"))?;
            let png = std::fs::read(path)?;
            let mut clipboard = LinuxClipboardBackend::new()?;
            clipboard.set_image(&png)?;
            std::thread::sleep(Duration::from_secs(10));
            println!(
                "png_bytes={}",
                clipboard.get_image().map(|p| p.len()).unwrap_or(0)
            );
        }
        Some("read") => {
            let mut clipboard = LinuxClipboardBackend::new()?;
            println!(
                "text={:?} png_bytes={:?} files={:?}",
                clipboard.get_text(),
                clipboard.get_image().map(|png| png.len()),
                clipboard.get_file_list()
            );
        }
        Some("files") => {
            let paths: Vec<std::path::PathBuf> = args.map(std::path::PathBuf::from).collect();
            if paths.is_empty() {
                let mut clipboard = LinuxClipboardBackend::new()?;
                println!("files={:?}", clipboard.get_file_list());
            } else {
                arboard::Clipboard::new()?.set().file_list(&paths)?;
                std::thread::sleep(Duration::from_secs(30));
            }
        }
        _ => anyhow::bail!("usage: cursor | read | text [value] | image <png> | files"),
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("linux_desktop_spike requires Linux and DISPLAY");
}
