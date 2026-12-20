pub mod autostart;

pub mod display_wake {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Child, Command, Stdio};

    pub struct DisplayWakeGuard(Option<Child>);

    pub fn wake() -> DisplayWakeGuard {
        let spawned = Command::new("systemd-inhibit")
            .args([
                "--what=sleep:idle",
                "--who=rcdesk",
                "--why=Remote desktop session",
                "--mode=block",
                "sh",
                "-c",
                "printf 'ready\\n'; exec sleep infinity",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(%err, "failed to start systemd-inhibit; session continues without it");
                return DisplayWakeGuard(None);
            }
        };
        let mut ready = String::new();
        let read = child
            .stdout
            .take()
            .map(|stdout| BufReader::new(stdout).read_line(&mut ready));
        if matches!(read, Some(Ok(1..))) && ready == "ready\n" {
            tracing::info!("logind sleep/idle inhibit acquired for remote session");
            return DisplayWakeGuard(Some(child));
        }
        let mut reason = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut reason);
        }
        let _ = child.wait();
        tracing::warn!(reason = %reason.trim(), "logind inhibit unavailable; session continues without it");
        DisplayWakeGuard(None)
    }

    impl Drop for DisplayWakeGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                if let Err(err) = child.kill() {
                    tracing::debug!(%err, "failed to stop systemd-inhibit");
                }
                if let Err(err) = child.wait() {
                    tracing::debug!(%err, "failed to reap systemd-inhibit");
                }
            }
        }
    }
}
