//! Cross-platform, cfg-free logic behind "start at login" (slice 2.6d):
//! resolving which path autostart should point at, plus the pure
//! string-manipulation each platform's mechanism is built from -- macOS
//! LaunchAgent plist XML (generation, escaping, and parsing our own
//! generated format back out) and Windows `Run` registry value formatting
//! and comparison. `platform::macos::autostart`/`platform::windows::autostart`
//! only wrap this with actual file/registry IO, so this half is unit
//! testable on any OS (see the plist/Run tests below); the platform halves
//! additionally have their own tests using a temp directory / can't be
//! tested at all without a Windows machine, respectively.
//!
//! Linux uses the current `rcdesk-host` directly and a systemd user unit;
//! macOS/Windows resolve the sibling tray agent as described below.
//!
//! Off by default everywhere: nothing in this module or its platform
//! counterparts runs at startup -- only `rcdesk-agent`'s "Start at login"
//! menu item, `rcdesk-host autostart on` and `rcdesk-host autostart restore`
//! (used by the installers) call `enable`. `restore` skips it when the user
//! switched autostart off in the agent menu: that choice is remembered as the
//! `autostart-disabled` marker file in the data directory (see
//! `mark_disabled`), so an update doesn't silently turn autostart back on.

use std::path::{Path, PathBuf};

#[cfg(not(target_os = "linux"))]
use anyhow::bail;
use anyhow::Context;

/// Resolves the absolute path autostart (the LaunchAgent plist / the `Run`
/// registry value / the Linux systemd unit) should point at.
///
/// Two callers, two different starting points, same function: `rcdesk-agent`
/// calls this from its own "Start at login" menu item, where the answer is
/// just its own `current_exe()`. `rcdesk-host`'s `autostart` CLI subcommand
/// calls it too, where `current_exe()` is `rcdesk-host` itself and the right
/// answer is instead the sibling `rcdesk-agent[.exe]` shipped in the same
/// directory (see docs/dev-run.md, docs/host-windows.md) -- an error with a
/// clear message if it isn't there.
///
/// Either way the result is canonicalized (`std::fs::canonicalize`) so a
/// relative or symlinked `current_exe()` still yields a path launchd/the
/// registry can launch directly; on Windows `canonicalize` prepends the
/// "verbatim" `\\?\` prefix, which `strip_verbatim_prefix` removes again --
/// see its own doc comment for why that prefix can't be left in.
pub fn agent_path() -> anyhow::Result<PathBuf> {
    let current =
        std::env::current_exe().context("failed to determine the current executable's path")?;

    #[cfg(target_os = "linux")]
    let target = current;
    #[cfg(not(target_os = "linux"))]
    let is_agent_binary = current
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| stem == "rcdesk-agent")
        .unwrap_or(false);

    #[cfg(not(target_os = "linux"))]
    let target = if is_agent_binary {
        current
    } else {
        let dir = current
            .parent()
            .context("the current executable has no parent directory")?;
        let candidate = sibling_agent_path(dir, cfg!(target_os = "windows"));
        if !candidate.exists() {
            bail!(
                "rcdesk-agent not found at {} -- it ships next to rcdesk-host, see docs/host-windows.md",
                candidate.display()
            );
        }
        candidate
    };

    let canonical = std::fs::canonicalize(&target)
        .with_context(|| format!("failed to canonicalize {}", target.display()))?;
    Ok(strip_verbatim_prefix(&canonical))
}

/// `rcdesk-agent`'s binary filename for the current OS. A plain parameter
/// (rather than reading `cfg!(target_os = "windows")` itself) so both
/// branches are testable from a single, OS-independent test run.
pub fn agent_binary_name(windows: bool) -> &'static str {
    if windows {
        "rcdesk-agent.exe"
    } else {
        "rcdesk-agent"
    }
}

/// Where `rcdesk-agent`'s binary should be, given the directory the other
/// binary of this same build (`rcdesk-host`, normally) was launched from.
/// Pure -- no filesystem access -- so `agent_path` above is the only part of
/// path resolution that needs a real executable on disk to test.
pub fn sibling_agent_path(exe_dir: &Path, windows: bool) -> PathBuf {
    exe_dir.join(agent_binary_name(windows))
}

/// Strips `std::fs::canonicalize`'s Windows "verbatim" prefix --
/// `\\?\C:\foo` -> `C:\foo`, `\\?\UNC\server\share` -> `\\server\share` --
/// which launchd doesn't apply to (this runs on macOS too, where it's
/// always a no-op) and the `Run` registry value must not carry: neither
/// launchd nor a plain `CreateProcess`-style launch-at-login entry
/// understands the verbatim form. Pure string manipulation, hence testable
/// on any OS without a real Windows path to canonicalize.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

// --- "disabled by user" marker -----------------------------------------------

const DISABLED_MARKER_FILE: &str = "autostart-disabled";

fn mark_disabled_in(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(DISABLED_MARKER_FILE), b"")
}

fn clear_disabled_in(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(DISABLED_MARKER_FILE)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn is_disabled_in(dir: &Path) -> bool {
    dir.join(DISABLED_MARKER_FILE).exists()
}

/// Records that the user turned autostart off on purpose (agent menu), so
/// installers' `autostart restore` leaves it off after an update.
pub fn mark_disabled() -> std::io::Result<()> {
    mark_disabled_in(&super::paths::data_dir())
}

/// Removes the "disabled by user" marker; a missing marker is not an error.
pub fn clear_disabled() -> std::io::Result<()> {
    clear_disabled_in(&super::paths::data_dir())
}

/// Whether the user turned autostart off on purpose (marker present).
pub fn is_disabled_by_user() -> bool {
    is_disabled_in(&super::paths::data_dir())
}

// --- macOS: LaunchAgent plist XML -------------------------------------------

pub const LAUNCH_AGENT_LABEL: &str = "app.rcdesk.agent";

/// Escapes the five XML predefined entities -- the only untrusted text
/// `generate_plist` embeds is a filesystem path, so this (not a full XML
/// writer) is all `enable` needs.
pub fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Builds `app.rcdesk.agent.plist`'s full content. `RunAtLoad=true` starts
/// it at every login; `KeepAlive.SuccessfulExit=false` restarts it only
/// after it dies unexpectedly (exit code != 0), not after a clean "Quit"
/// (exit 0) from its own menu -- see slice 2.6d's plan. `ProcessType
/// Interactive` + `LimitLoadToSessionType Aqua` keep it tied to the GUI
/// login session it's meant for, same as manually checking "Open at Login"
/// in System Settings would.
pub fn generate_plist(agent: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{path}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
</dict>
</plist>
"#,
        label = LAUNCH_AGENT_LABEL,
        path = escape_xml(&agent.to_string_lossy()),
    )
}

/// Parses `ProgramArguments[0]` back out of a plist generated by
/// `generate_plist` above. Not a general plist parser -- just enough to
/// round-trip our own fixed format, which is all
/// `platform::macos::autostart::is_enabled` needs to compare the stored path
/// against the current one.
pub fn parse_program_arguments_path(xml: &str) -> Option<String> {
    let after_key = xml.split_once("<key>ProgramArguments</key>")?.1;
    let after_array = after_key.split_once("<array>")?.1;
    let after_string = after_array.split_once("<string>")?.1;
    let (inner, _) = after_string.split_once("</string>")?;
    Some(unescape_xml(inner))
}

// --- Linux: systemd user unit ------------------------------------------

pub const LINUX_UNIT_NAME: &str = "rcdesk.service";

pub fn generate_linux_unit(host: &Path) -> String {
    let path = host.to_string_lossy();
    let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "[Unit]\nDescription=rcdesk remote desktop host\nAfter=graphical-session.target\n\n[Service]\nType=simple\nExecStart=\"{escaped}\" serve --server wss://rcdesk.app/ws\nRestart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n"
    )
}

pub fn generate_linux_unit_with_display(
    host: &Path,
    display: Option<&str>,
    xauthority: Option<&str>,
) -> String {
    let mut environment = String::new();
    for (name, value) in [("DISPLAY", display), ("XAUTHORITY", xauthority)] {
        if let Some(value) = value {
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            environment.push_str(&format!("Environment=\"{name}={escaped}\"\n"));
        }
    }
    generate_linux_unit(host).replacen(
        "[Service]\nType=simple\n",
        &format!("[Service]\nType=simple\n{environment}"),
        1,
    )
}

pub fn linux_unit_matches(unit: &str, host: &Path) -> bool {
    let expected = generate_linux_unit(host);
    let exec_start = expected
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .unwrap();
    unit.lines().any(|line| line == exec_start)
}

// --- Windows: HKCU Run value -------------------------------------------

/// The value name `platform::windows::autostart` reads/writes under
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub const RUN_VALUE_NAME: &str = "rcdesk";

/// The literal string `enable` writes to (and `is_enabled` compares
/// against) the `rcdesk` `Run` value: the agent's path in double quotes, the
/// form Explorer/`CreateProcess` expect for a path that might contain
/// spaces.
pub fn format_run_value(agent: &Path) -> String {
    format!("\"{}\"", agent.display())
}

/// Whether a `Run` value already read back from the registry (`stored`)
/// points at `agent`, comparing case-insensitively -- Windows paths are, and
/// a reinstall to a differently-cased path component shouldn't make an
/// already-enabled autostart read back as off.
pub fn run_value_matches(stored: &str, agent: &Path) -> bool {
    stored.to_lowercase() == format_run_value(agent).to_lowercase()
}

/// D83c: имя машинного `HKLM\...\Run`-значения, которое служба прописывает
/// для запуска `rcdesk-agent.exe` (просмотрщик PIN) при входе любого
/// пользователя. Отличается от `RUN_VALUE_NAME`, чтобы `autostart on/off`
/// пользователя его не затрагивал.
pub const MACHINE_RUN_VALUE_NAME: &str = "rcdesk-viewer";

/// Нужно ли (пере)записать машинное значение: его нет или оно не указывает
/// на `agent` (сравнение как в `run_value_matches`).
pub fn machine_run_value_needs_write(stored: Option<&str>, agent: &Path) -> bool {
    match stored {
        Some(stored) => !run_value_matches(stored, agent),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "rcdesk-autostart-marker-test-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    #[test]
    fn marker_absent_by_default() {
        let dir = scratch_dir("absent");
        assert!(!is_disabled_in(&dir));
    }

    #[test]
    fn mark_creates_missing_dir_then_clear_removes() {
        let dir = scratch_dir("round-trip");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!dir.exists());

        mark_disabled_in(&dir).unwrap();
        assert!(dir.join(DISABLED_MARKER_FILE).exists());
        assert!(is_disabled_in(&dir));

        // Marking twice is fine.
        mark_disabled_in(&dir).unwrap();

        clear_disabled_in(&dir).unwrap();
        assert!(!is_disabled_in(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_missing_marker_is_ok() {
        let dir = scratch_dir("clear-missing");
        clear_disabled_in(&dir).unwrap();
    }

    #[test]
    fn sibling_agent_path_picks_name_by_os() {
        let dir = Path::new("/opt/rcdesk");
        assert_eq!(
            sibling_agent_path(dir, false),
            PathBuf::from("/opt/rcdesk/rcdesk-agent")
        );
        assert_eq!(
            sibling_agent_path(dir, true),
            PathBuf::from("/opt/rcdesk/rcdesk-agent.exe")
        );
    }

    #[test]
    fn strip_verbatim_prefix_removes_local_prefix() {
        let path = Path::new(r"\\?\C:\Program Files\rcdesk\rcdesk-agent.exe");
        assert_eq!(
            strip_verbatim_prefix(path),
            PathBuf::from(r"C:\Program Files\rcdesk\rcdesk-agent.exe")
        );
    }

    #[test]
    fn strip_verbatim_prefix_rewrites_unc_prefix() {
        let path = Path::new(r"\\?\UNC\server\share\rcdesk-agent.exe");
        assert_eq!(
            strip_verbatim_prefix(path),
            PathBuf::from(r"\\server\share\rcdesk-agent.exe")
        );
    }

    #[test]
    fn strip_verbatim_prefix_is_a_no_op_without_the_prefix() {
        let path = Path::new("/Applications/rcdesk-agent");
        assert_eq!(strip_verbatim_prefix(path), path.to_path_buf());
    }

    #[test]
    fn generate_plist_contains_all_keys() {
        let xml = generate_plist(Path::new("/Applications/rcdesk-agent"));
        for needle in [
            "<key>Label</key>",
            "<string>app.rcdesk.agent</string>",
            "<key>ProgramArguments</key>",
            "<array>",
            "<string>/Applications/rcdesk-agent</string>",
            "<key>RunAtLoad</key>",
            "<true/>",
            "<key>KeepAlive</key>",
            "<key>SuccessfulExit</key>",
            "<false/>",
            "<key>ProcessType</key>",
            "<string>Interactive</string>",
            "<key>LimitLoadToSessionType</key>",
            "<string>Aqua</string>",
        ] {
            assert!(xml.contains(needle), "missing {needle:?} in:\n{xml}");
        }
    }

    #[test]
    fn escape_xml_escapes_all_five_entities() {
        assert_eq!(
            escape_xml(r#"a & b < c > d " e ' f"#),
            "a &amp; b &lt; c &gt; d &quot; e &apos; f"
        );
    }

    #[test]
    fn plist_round_trips_a_path_with_special_characters() {
        let path = Path::new("/Users/a & b/<rcdesk> \"agent\"/rcdesk-agent");
        let xml = generate_plist(path);
        assert_eq!(
            parse_program_arguments_path(&xml).as_deref(),
            Some(path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn plist_round_trips_a_plain_path() {
        let path = Path::new("/Applications/rcdesk-agent");
        let xml = generate_plist(path);
        assert_eq!(
            parse_program_arguments_path(&xml).as_deref(),
            Some(path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn linux_unit_runs_console_host_in_user_session() {
        let host = Path::new("/opt/rc desk/rcdesk-host");
        let unit = generate_linux_unit(host);
        assert!(unit
            .contains("ExecStart=\"/opt/rc desk/rcdesk-host\" serve --server wss://rcdesk.app/ws"));
        assert!(unit.contains("After=graphical-session.target"));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(linux_unit_matches(&unit, host));
        assert!(!linux_unit_matches(
            &unit,
            Path::new("/usr/bin/rcdesk-host")
        ));
    }

    #[test]
    fn linux_unit_preserves_gui_environment_for_future_logins() {
        let unit = generate_linux_unit_with_display(
            Path::new("/usr/bin/rcdesk-host"),
            Some(":0"),
            Some("/home/user/.Xauthority"),
        );
        assert!(unit.contains("Environment=\"DISPLAY=:0\""));
        assert!(unit.contains("Environment=\"XAUTHORITY=/home/user/.Xauthority\""));
        assert!(linux_unit_matches(&unit, Path::new("/usr/bin/rcdesk-host")));
        assert!(!linux_unit_matches(&unit, Path::new("/usr/bin/other-host")));
    }

    #[test]
    fn linux_unit_escapes_gui_environment() {
        let unit = generate_linux_unit_with_display(
            Path::new("/usr/bin/rcdesk-host"),
            Some(":0\\\""),
            None,
        );
        assert!(unit.contains("Environment=\"DISPLAY=:0\\\\\\\"\""));
        assert!(!unit.contains("Environment=\"XAUTHORITY="));
    }

    #[test]
    fn packaged_linux_unit_matches_generated_unit() {
        assert_eq!(
            generate_linux_unit(Path::new("/usr/bin/rcdesk-host")),
            include_str!("../../../installer/linux/rcdesk.service").replace("\r\n", "\n")
        );
    }

    #[test]
    fn linux_unit_escapes_quotes_and_backslashes() {
        let unit = generate_linux_unit(Path::new("/tmp/a\\b\"c"));
        assert!(unit.contains("ExecStart=\"/tmp/a\\\\b\\\"c\""));
    }

    #[test]
    fn format_run_value_quotes_the_path() {
        assert_eq!(
            format_run_value(Path::new(r"C:\rcdesk\rcdesk-agent.exe")),
            r#""C:\rcdesk\rcdesk-agent.exe""#
        );
    }

    #[test]
    fn run_value_matches_is_case_insensitive() {
        let agent = Path::new(r"C:\rcdesk\rcdesk-agent.exe");
        assert!(run_value_matches(r#""c:\rcdesk\rcdesk-agent.exe""#, agent));
        assert!(!run_value_matches(r#""C:\other\rcdesk-agent.exe""#, agent));
    }

    #[test]
    fn machine_run_value_name_differs_from_user_one() {
        assert_ne!(MACHINE_RUN_VALUE_NAME, RUN_VALUE_NAME);
    }

    #[test]
    fn machine_run_value_needs_write_when_absent_or_different() {
        let agent = Path::new(r"C:\Program Files\rcdesk\rcdesk-agent.exe");
        assert!(machine_run_value_needs_write(None, agent));
        assert!(machine_run_value_needs_write(
            Some(r#""C:\old\rcdesk-agent.exe""#),
            agent
        ));
        assert!(machine_run_value_needs_write(Some(""), agent));
    }

    #[test]
    fn machine_run_value_not_rewritten_when_matching_ignoring_case() {
        let agent = Path::new(r"C:\Program Files\rcdesk\rcdesk-agent.exe");
        let stored = format_run_value(agent);
        assert!(!machine_run_value_needs_write(Some(&stored), agent));
        assert!(!machine_run_value_needs_write(
            Some(&stored.to_uppercase()),
            agent
        ));
    }
}
