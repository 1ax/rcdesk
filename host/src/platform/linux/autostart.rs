use std::path::{Path, PathBuf};
use std::process::Command;

use crate::agent::autostart::{
    generate_linux_unit_with_display, linux_unit_matches, LINUX_UNIT_NAME,
};
use anyhow::{bail, Context};

fn unit_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("systemd/user")
}

fn unit_path() -> PathBuf {
    unit_dir().join(LINUX_UNIT_NAME)
}

fn require_gui_session() -> anyhow::Result<()> {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        bail!("autostart on/restore требует активной GUI-сессии (DISPLAY или WAYLAND_DISPLAY)");
    }
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        bail!("systemd user bus недоступен: не задан XDG_RUNTIME_DIR");
    }
    Ok(())
}

fn systemctl(args: &[&str]) -> anyhow::Result<()> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("failed to run systemctl --user")?;
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    bail!("systemctl --user {}: {}", args.join(" "), reason.trim())
}

pub fn enable(host: &Path) -> anyhow::Result<()> {
    require_gui_session()?;
    let path = unit_path();
    crate::agent::paths::make_private_dir(path.parent().unwrap())?;
    let display = std::env::var("DISPLAY").ok();
    let xauthority = std::env::var("XAUTHORITY").ok();
    std::fs::write(
        &path,
        generate_linux_unit_with_display(host, display.as_deref(), xauthority.as_deref()),
    )
    .with_context(|| format!("failed to write {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", LINUX_UNIT_NAME])
}

pub fn disable() -> anyhow::Result<()> {
    systemctl(&["disable", "--now", LINUX_UNIT_NAME])?;
    match std::fs::remove_file(unit_path()) {
        Ok(()) => {
            systemctl(&["daemon-reload"])?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub fn is_enabled(host: &Path) -> anyhow::Result<bool> {
    let unit = match std::fs::read_to_string(unit_path()) {
        Ok(unit) => unit,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if !linux_unit_matches(&unit, host) {
        return Ok(false);
    }
    let status = Command::new("systemctl")
        .args(["--user", "is-enabled", LINUX_UNIT_NAME])
        .status()
        .context("failed to run systemctl --user is-enabled")?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_lives_in_user_systemd_directory() {
        assert!(unit_path().ends_with("systemd/user/rcdesk.service"));
    }
}
