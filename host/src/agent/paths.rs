//! Per-user log/data directories for the host and tray agent.
//! `ARCHITECTURE.md` §4.1. Env-only (`HOME`/`LOCALAPPDATA`/XDG) -- no `dirs`
//! crate, no new dependency.

use std::path::PathBuf;

/// `~/Library/Logs/rcdesk/` on macOS, `%LOCALAPPDATA%\rcdesk\logs\` on
/// Windows, `$XDG_STATE_HOME/rcdesk` on Linux.
pub fn log_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir().join("Library/Logs/rcdesk")
    }
    #[cfg(target_os = "windows")]
    {
        local_app_data().join("rcdesk").join("logs")
    }
    #[cfg(target_os = "linux")]
    {
        linux_log_dir(
            std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            std::env::var_os("HOME").map(PathBuf::from),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        std::env::temp_dir().join("rcdesk-logs")
    }
}

/// `~/Library/Application Support/rcdesk/` on macOS, `%LOCALAPPDATA%\rcdesk\`
/// on Windows, `$XDG_DATA_HOME/rcdesk` on Linux.
pub fn data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir().join("Library/Application Support/rcdesk")
    }
    #[cfg(target_os = "windows")]
    {
        local_app_data().join("rcdesk")
    }
    #[cfg(target_os = "linux")]
    {
        linux_data_dir(
            std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
            std::env::var_os("HOME").map(PathBuf::from),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        std::env::temp_dir().join("rcdesk-data")
    }
}

/// Машинный каталог данных полного режима (слайс 4.1a):
/// `%ProgramData%\rcdesk\`. Берётся из переменной окружения `ProgramData`
/// (как `LOCALAPPDATA` выше, без Win32-вызова): она задана и у службы
/// SYSTEM, и у пользователя; запасной вариант -- `C:\ProgramData`.
/// Каталог создаётся и закрывается DACL командой `service install`.
#[cfg(target_os = "windows")]
pub fn machine_data_dir() -> PathBuf {
    PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string()))
        .join("rcdesk")
}

/// Логи полного режима: `%ProgramData%\rcdesk\logs\`.
#[cfg(target_os = "windows")]
pub fn machine_log_dir() -> PathBuf {
    machine_data_dir().join("logs")
}

/// Машинный каталог данных полного режима macOS (D51, под-шаг 2):
/// `/Library/Application Support/rcdesk`. Общий для роли «сеанс» и роли
/// «экран входа» (root), иначе у них были бы разные `host_id`.
#[cfg(target_os = "macos")]
pub fn machine_data_dir() -> PathBuf {
    PathBuf::from(crate::fullmode::MACHINE_DATA_DIR)
}

/// Логи полного режима macOS: `/Library/Logs/rcdesk`.
#[cfg(target_os = "macos")]
pub fn machine_log_dir() -> PathBuf {
    PathBuf::from(crate::fullmode::MACHINE_LOG_DIR)
}

/// Каталог `device.json`/`access.json` на macOS: машинный, если установлен
/// полный режим (состояние общее для обеих ролей), иначе пользовательский.
#[cfg(target_os = "macos")]
pub fn state_dir() -> PathBuf {
    state_dir_in(crate::fullmode::is_installed())
}

/// Чистая часть [`state_dir`]: выбор каталога по признаку полного режима.
#[cfg(target_os = "macos")]
pub fn state_dir_in(full_mode: bool) -> PathBuf {
    if full_mode {
        machine_data_dir()
    } else {
        data_dir()
    }
}

#[cfg(target_os = "macos")]
fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_string()))
}

#[cfg(target_os = "linux")]
fn linux_data_dir(xdg_data: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    xdg_data
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|path| path.join(".local/share")))
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("rcdesk")
}

#[cfg(target_os = "linux")]
fn linux_log_dir(xdg_state: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    xdg_state
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|path| path.join(".local/state")))
        .unwrap_or_else(|| PathBuf::from(".local/state"))
        .join("rcdesk")
}

#[cfg(target_os = "linux")]
pub(crate) fn make_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(target_os = "windows")]
fn local_app_data() -> PathBuf {
    PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_dir_and_data_dir_differ() {
        assert_ne!(log_dir(), data_dir());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_paths_honor_absolute_xdg_dirs() {
        assert_eq!(
            linux_data_dir(Some(PathBuf::from("/xdg/data")), None),
            PathBuf::from("/xdg/data/rcdesk")
        );
        assert_eq!(
            linux_log_dir(Some(PathBuf::from("/xdg/state")), None),
            PathBuf::from("/xdg/state/rcdesk")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_paths_fall_back_to_home_and_ignore_relative_xdg_dirs() {
        let home = Some(PathBuf::from("/home/test"));
        assert_eq!(
            linux_data_dir(Some(PathBuf::from("relative")), home.clone()),
            PathBuf::from("/home/test/.local/share/rcdesk")
        );
        assert_eq!(
            linux_log_dir(None, home),
            PathBuf::from("/home/test/.local/state/rcdesk")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_paths_are_under_the_library_directory() {
        assert!(log_dir().ends_with("Library/Logs/rcdesk"));
        assert!(data_dir().ends_with("Library/Application Support/rcdesk"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_machine_paths_are_absolute_and_distinct() {
        assert!(machine_data_dir().is_absolute());
        assert!(machine_log_dir().is_absolute());
        assert_ne!(machine_data_dir(), machine_log_dir());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn state_dir_in_picks_machine_dir_only_in_full_mode() {
        assert_eq!(state_dir_in(true), machine_data_dir());
        assert_eq!(state_dir_in(false), data_dir());
    }
}
