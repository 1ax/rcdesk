#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod other;
#[cfg(unix)]
mod unix_netifs;
#[cfg(target_os = "windows")]
pub mod windows;

/// `rcdesk-agent`'s minimal main-thread event loop (slice 2.6c) --
/// `platform::macos::event_loop`/`platform::windows::event_loop`
/// re-exported under one cfg-free path so `agent_main` doesn't need its own
/// per-OS `use`. `macos` itself stays a private module (see `mod macos`
/// above); this re-export is what makes `pump` (and, on macOS, `init`)
/// reachable from outside `platform` at all.
#[cfg(target_os = "macos")]
pub use macos::event_loop;
#[cfg(target_os = "windows")]
pub use windows::event_loop;

/// "Stay awake for this session" (slice 2.6c) -- `platform::macos::activity`
/// re-exported the same way `event_loop` is above, so `agent_main` can name
/// it as `platform::activity::SessionActivity` without reaching into the
/// private `macos` module itself. No Windows re-export here: the Windows
/// equivalent (`platform::windows::power`) is reachable directly, since
/// `windows` (unlike `macos`) is already a `pub mod`.
#[cfg(target_os = "macos")]
pub use macos::activity;

/// "Start at login" (slice 2.6d) -- `platform::{macos,windows,other}::autostart`
/// re-exported under one cfg-free path the same way `event_loop` is above,
/// so `agent_main`/`rcdesk-host`'s `autostart` CLI subcommand can call
/// `platform::autostart::{is_enabled,enable,disable}` without their own
/// per-OS `use`. Linux has a systemd user implementation; unsupported targets
/// retain the `other` error implementation.
#[cfg(target_os = "macos")]
pub use macos::autostart;
/// Окно «Разрешить подключение?» (AD-4, D94): `ask_consent(имя, таймаут)`.
/// macOS -- `osascript`, Windows -- `WTSSendMessageW`, остальные -- без окна.
#[cfg(target_os = "macos")]
pub use macos::consent;
/// Шторка (4.2c2): только macOS, только `rcdesk-agent`.
#[cfg(target_os = "macos")]
pub use macos::curtain;
/// Платформенный IO полного режима macOS (D51): установка системного
/// LaunchAgent, владелец консоли, `euid`. Чистая логика -- `crate::fullmode`.
#[cfg(target_os = "macos")]
pub use macos::fullmode;
/// Переключение раскладки (4.6c): только macOS.
#[cfg(target_os = "macos")]
pub use macos::input_source;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub use other::consent;
#[cfg(target_os = "windows")]
pub use windows::consent;

/// Дешёвый опрос геометрии дисплеев (V-2): только macOS.
#[cfg(target_os = "macos")]
pub use macos::displays;

/// Будит спящий дисплей при старте сеанса (4.6a). macOS -- реальная
/// IOKit-ассерция, остальные платформы -- no-op guard (поведение не меняется).
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{autostart, display_wake};
#[cfg(target_os = "macos")]
pub use macos::display_wake;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub mod display_wake {
    /// Заглушка: на этой платформе будить нечего.
    pub struct DisplayWakeGuard;

    pub fn wake() -> DisplayWakeGuard {
        DisplayWakeGuard
    }
}
/// Разрешение системного таймера для видеоконвейера (аудит V-3). На Windows
/// таймер по умолчанию тикает раз в 15,6 мс, из-за чего `thread::sleep` пейсера
/// захвата и короткие `tokio::time::sleep` RTP-пейсинга квантуются до 15,6 мс;
/// guard держит `timeBeginPeriod(1)`. На Win10 2004+ разрешение действует на
/// процесс, а вызовы считаются счётчиком, поэтому перекрытие старого и нового
/// guard при пересборке конвейера безопасно. На остальных ОС -- заглушка.
#[cfg(target_os = "windows")]
pub mod timer_resolution {
    pub use super::windows::timer::high_resolution;
    pub use super::windows::timer::TimerResolution as Guard;
}
#[cfg(not(target_os = "windows"))]
pub mod timer_resolution {
    /// Заглушка: таймер на этой платформе не нужно трогать.
    pub struct Guard;

    pub fn high_resolution() -> Guard {
        Guard
    }
}
/// Ctrl+Alt+Del из сеанса (D46): на Windows -- запрос службе (она вызывает `SendSAS`), на остальных
/// платформах -- заглушка без эффекта.
#[cfg(target_os = "windows")]
pub mod sas {
    pub use super::windows::sas::request;

    pub const SUPPORTED: bool = true;
}
#[cfg(not(target_os = "windows"))]
pub mod sas {
    pub const SUPPORTED: bool = false;

    /// Заглушка: SAS есть только на Windows.
    pub fn request() {
        tracing::warn!("ctrl+alt+del is not supported on this platform, ignoring");
    }
}
/// Следование потока за входным рабочим столом (D45a): на Windows --
/// `OpenInputDesktop` + `SetThreadDesktop` (экран блокировки, UAC),
/// на остальных платформах -- заглушки без эффекта.
#[cfg(target_os = "windows")]
pub use windows::desktop;
#[cfg(not(target_os = "windows"))]
pub mod desktop {
    /// Заглушка: следовать не за чем.
    pub fn enable() {}

    pub fn is_enabled() -> bool {
        false
    }

    pub fn sync_thread() -> bool {
        false
    }

    pub fn sync_thread_now() -> bool {
        false
    }
}
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub use other::autostart;
#[cfg(target_os = "windows")]
pub use windows::autostart;

/// "Is the foreground window running elevated relative to us" (slice
/// 2.6e) -- re-exported the same way `event_loop` is above, so
/// `signaling::start_session`'s background watcher can name it as
/// `platform::elevation::foreground_input_blocked`. `windows` (unlike
/// `macos`) is already `pub mod`, so this re-export exists purely for the
/// same cfg-free-path consistency `event_loop`'s doc comment explains, not
/// because the module would otherwise be unreachable. No macOS/other
/// re-export: the check is meaningless off Windows (no UIPI), so `windows`
/// is the only platform module with an `elevation` submodule at all.
#[cfg(target_os = "windows")]
pub use windows::elevation;

/// Самообновление (D50c): имя ассета, путь к curl и запуск установщика --
/// `platform::{macos,windows,other}::update` под одним cfg-free путём.
#[cfg(target_os = "macos")]
pub use macos::update;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub use other::update;
#[cfg(target_os = "windows")]
pub use windows::update;

/// Сетевые интерфейсы для Wake-on-LAN (слайс W): unix-реализация на
/// `getifaddrs`, Windows -- на `GetAdaptersAddresses`, под одним cfg-free
/// путём `platform::netifs::raw_ifaces`.
pub mod netifs {
    #[cfg(unix)]
    pub use super::unix_netifs::raw_ifaces;
    #[cfg(target_os = "windows")]
    pub use super::windows::netifs::raw_ifaces;
}

#[cfg(target_os = "macos")]
pub fn name() -> &'static str {
    macos::name()
}

#[cfg(target_os = "windows")]
pub fn name() -> &'static str {
    windows::name()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn name() -> &'static str {
    other::name()
}

/// This computer's user-visible name, used by `app::resolve_host_name` as
/// the preferred default for `serve --name` (ahead of `$HOSTNAME`) so a
/// host registers under something the owner actually recognizes -- see that
/// function's doc comment for the full fallback chain. `None` when the
/// platform has no such name, or it comes back empty.
#[cfg(target_os = "macos")]
pub fn computer_name() -> Option<String> {
    macos::computer_name()
}

#[cfg(target_os = "windows")]
pub fn computer_name() -> Option<String> {
    windows::computer_name()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn computer_name() -> Option<String> {
    other::computer_name()
}

/// This host's OS as reported to the client over the `control` channel
/// (`ControlMessage::HostInfo`, slice 3.5f) -- e.g. so the client can decide
/// whether Cmd should act as Ctrl for this session (Mac client, Windows
/// host only; see `web/src/keyRemap.ts`'s `cmdAsCtrlApplies`). Re-exported
/// the same cfg-free-path way `name()`/`computer_name()` above are, even
/// though (unlike those) its whole body already lives here rather than in a
/// per-platform submodule -- there's nothing platform-specific to call into,
/// just a different `proto::control::HostOs` value per `cfg`.
#[cfg(target_os = "macos")]
pub fn host_os() -> proto::control::HostOs {
    proto::control::HostOs::Macos
}

#[cfg(target_os = "windows")]
pub fn host_os() -> proto::control::HostOs {
    proto::control::HostOs::Windows
}

#[cfg(target_os = "linux")]
pub fn host_os() -> proto::control::HostOs {
    proto::control::HostOs::Linux
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn host_os() -> proto::control::HostOs {
    proto::control::HostOs::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_non_empty() {
        assert!(!name().is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn name_matches_std_consts_os() {
        assert_eq!(name(), std::env::consts::OS);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn computer_name_returns_something_on_macos() {
        let name = computer_name().expect("macOS should always report a computer name");
        assert!(!name.is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn computer_name_returns_something_on_windows() {
        let name = computer_name().expect("COMPUTERNAME should be set on any real Windows box");
        assert!(!name.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn host_os_is_macos_on_macos() {
        assert_eq!(host_os(), proto::control::HostOs::Macos);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn host_os_is_windows_on_windows() {
        assert_eq!(host_os(), proto::control::HostOs::Windows);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_os_is_linux_on_linux() {
        assert_eq!(host_os(), proto::control::HostOs::Linux);
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    #[test]
    fn host_os_is_other_elsewhere() {
        assert_eq!(host_os(), proto::control::HostOs::Other);
    }
}
