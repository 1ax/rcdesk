//! Окно «Разрешить подключение?» на macOS (слайс AD, AD-4, D94): `osascript`
//! с `display dialog`. Имя пользователя уходит ТОЛЬКО через `argv` -- в текст
//! скрипта не подставляется (иначе имя с кавычкой исполнило бы чужой
//! AppleScript). Ни одна кнопка не выбрана заранее (нет `default button`).

use std::ffi::c_void;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFBoolean, CFString};
use objc2_core_graphics::CGSessionCopyCurrentDictionary;

use crate::consent::ConsentAnswer;

/// Запас сверх таймаута окна, после которого `osascript` убивается.
const KILL_GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);

const BUTTON_ALLOW: &str = "Разрешить";

/// Скрипт: `argv` = [имя, секунды]. Печатает `кнопка|gave_up` либо `cancel`
/// (закрытие окна/Esc -- ошибка -128).
const SCRIPT: [&str; 11] = [
    "on run argv",
    "set who to item 1 of argv",
    "set secs to (item 2 of argv) as integer",
    "set msg to \"Техподдержка: \" & who & \" хочет подключиться к этому компьютеру и управлять им.\" & return & return & \"Разрешить? Без ответа через \" & secs & \" секунд подключение будет отклонено.\"",
    "try",
    "set r to display dialog msg with title \"rcdesk\" buttons {\"Отклонить\", \"Разрешить\"} with icon caution giving up after secs",
    "return (button returned of r) & \"|\" & (gave up of r as text)",
    "on error",
    "return \"cancel\"",
    "end try",
    "end run",
];

/// Разбор вывода `osascript`: «Разрешить|false» -> Allowed, «…|true» ->
/// TimedOut, остальное («Отклонить», `cancel`, пусто) -> Declined.
fn parse_output(output: &str) -> ConsentAnswer {
    let output = output.trim();
    let (button, gave_up) = output.split_once('|').unwrap_or((output, "false"));
    if gave_up.trim() == "true" {
        ConsentAnswer::TimedOut
    } else if button.trim() == BUTTON_ALLOW {
        ConsentAnswer::Allowed
    } else {
        ConsentAnswer::Declined
    }
}

fn session_bool(key: &'static str) -> Option<bool> {
    let dict = CGSessionCopyCurrentDictionary()?;
    let key = CFString::from_static_str(key);
    // Safety: ключ -- валидный CFString; для отсутствующего ключа вернётся null,
    // для присутствующего -- CFBoolean (по документации CGSession).
    unsafe {
        let value = dict.value(&*key as *const CFString as *const c_void);
        (value as *const CFBoolean).as_ref().map(CFBoolean::value)
    }
}

/// Причина, по которой спрашивать некого, либо `None`.
fn nobody_reason() -> Option<&'static str> {
    if CGSessionCopyCurrentDictionary().is_none() {
        return Some("нет GUI-сеанса пользователя (LoginWindow)");
    }
    // `kCGSSessionOnConsoleKey` = false: сеанс пользователя в фоне (быстрое
    // переключение), экран показывает другого пользователя или LoginWindow.
    if session_bool("kCGSSessionOnConsoleKey") == Some(false) {
        return Some("сеанс пользователя не на консоли");
    }
    if super::curtain::screen_is_locked() {
        return Some("экран заблокирован");
    }
    None
}

/// Спрашивает пользователя этого Mac; блокирует поток до ответа или `timeout`.
pub fn ask_consent(name: &str, timeout: Duration) -> ConsentAnswer {
    if let Some(reason) = nobody_reason() {
        tracing::info!(reason, "consent: спросить некого, пускаем без вопроса");
        return ConsentAnswer::NobodyThere;
    }
    let secs = timeout.as_secs().max(1);
    let mut command = Command::new("/usr/bin/osascript");
    for line in SCRIPT {
        command.arg("-e").arg(line);
    }
    command
        .arg(name)
        .arg(secs.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(%err, "consent: не удалось запустить osascript, подключение отклонено");
            return ConsentAnswer::TimedOut;
        }
    };
    let deadline = Instant::now() + timeout + KILL_GRACE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                tracing::warn!("consent: osascript завис, убиваем");
                let _ = child.kill();
                let _ = child.wait();
                return ConsentAnswer::TimedOut;
            }
            Ok(None) => std::thread::sleep(POLL),
            Err(err) => {
                tracing::warn!(%err, "consent: ожидание osascript не удалось");
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status else {
        return ConsentAnswer::Declined;
    };
    if !status.success() {
        return ConsentAnswer::Declined;
    }
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut output);
    }
    parse_output(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_button_is_allowed() {
        assert_eq!(parse_output("Разрешить|false\n"), ConsentAnswer::Allowed);
    }

    #[test]
    fn giving_up_is_a_timeout() {
        assert_eq!(parse_output("|true\n"), ConsentAnswer::TimedOut);
        assert_eq!(parse_output("Разрешить|true"), ConsentAnswer::TimedOut);
    }

    #[test]
    fn decline_cancel_and_garbage_are_declined() {
        assert_eq!(parse_output("Отклонить|false"), ConsentAnswer::Declined);
        assert_eq!(parse_output("cancel"), ConsentAnswer::Declined);
        assert_eq!(parse_output(""), ConsentAnswer::Declined);
    }

    #[test]
    fn script_never_interpolates_the_name_or_sets_a_default_button() {
        let script = SCRIPT.join("\n");
        assert!(!script.contains("default button"));
        assert!(script.contains("item 1 of argv"));
    }

    #[test]
    fn script_compiles() {
        let dir =
            std::env::temp_dir().join(format!("rcdesk-consent-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut command = Command::new("/usr/bin/osacompile");
        command.arg("-o").arg(dir.join("c.scpt"));
        for line in SCRIPT {
            command.arg("-e").arg(line);
        }
        let status = command.status().expect("osacompile");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success(), "AppleScript не компилируется");
    }
}
