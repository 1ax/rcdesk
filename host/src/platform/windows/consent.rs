//! Окно «Разрешить подключение?» на Windows (слайс AD, AD-4, D94).
//!
//! `WTSSendMessageW` показывает `MessageBox` в СВОЕЙ сеансе процесса: работает
//! и в лёгком режиме (процесс пользователя), и в полном (помощник SYSTEM в
//! консольной сессии, где обычный `MessageBox` пользователь не увидел бы).
//! Кнопка по умолчанию -- «Нет» (`MB_DEFBUTTON2`), чтобы случайный Enter не
//! разрешил сеанс. Таймаут окна -- сама системная функция (`timeout`).
//!
//! Компилируется только на `windows-latest` в CI: сигнатуры сверены с
//! исходником `windows` 0.61.3 (`Win32/System/RemoteDesktop`).

use std::time::Duration;

use windows::core::{HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSFreeMemory, WTSQuerySessionInformationW, WTSSendMessageW, WTSUserName,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    IDNO, IDTIMEOUT, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    MESSAGEBOX_RESULT,
};

use crate::consent::ConsentAnswer;

const TITLE: &str = "rcdesk";

/// Текст окна.
fn message_text(name: &str) -> String {
    format!(
        "Техподдержка: {name} хочет подключиться к этому компьютеру и управлять им.\n\n\
         Разрешить? Без ответа через 30 секунд подключение будет отклонено."
    )
}

/// Ответ `WTSSendMessageW` -> ответ пользователя.
fn answer_from_response(response: MESSAGEBOX_RESULT) -> ConsentAnswer {
    if response == IDYES {
        ConsentAnswer::Allowed
    } else if response == IDNO {
        ConsentAnswer::Declined
    } else if response == IDTIMEOUT {
        ConsentAnswer::TimedOut
    } else {
        // Неожиданный код -- не разрешаем.
        ConsentAnswer::Declined
    }
}

/// Номер сеанса этого процесса.
fn own_session() -> Option<u32> {
    let mut session = 0u32;
    // Safety: `session` -- валидный out-параметр.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.ok()?;
    Some(session)
}

/// В сеансе нет вошедшего пользователя (имя пустое).
fn session_has_no_user(session: u32) -> bool {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    // Safety: `buffer`/`bytes` -- валидные out-параметры; буфер выделяет система
    // и освобождается `WTSFreeMemory` ниже.
    let queried =
        unsafe { WTSQuerySessionInformationW(None, session, WTSUserName, &mut buffer, &mut bytes) };
    if queried.is_err() || buffer.is_null() {
        return false;
    }
    // Safety: после успешного вызова `buffer` -- нуль-терминированная UTF-16 строка.
    let empty = unsafe { buffer.as_wide() }.is_empty();
    // Safety: буфер выдан `WTSQuerySessionInformationW`, больше не используется.
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    empty
}

/// Входной рабочий стол недоступен процессу с «отказано в доступе» -- так
/// выглядит экран блокировки/вход (`Winlogon`) для процесса пользователя.
/// Помощник SYSTEM (полный режим) открывает любой рабочий стол и проверяет
/// имя через `desktop::input_desktop_name`.
fn input_desktop_is_not_default() -> bool {
    // Safety: параметры -- значения по умолчанию; при ошибке возвращается `Err`.
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(hdesk) => {
            let name = super::desktop::name_of(hdesk);
            // Safety: `hdesk` открыт выше и больше не нужен.
            let _ = unsafe { CloseDesktop(hdesk) };
            matches!(name, Some(name) if !name.eq_ignore_ascii_case("Default"))
        }
        Err(err) => err.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0),
    }
}

/// Спрашивает пользователя этого ПК; блокирует поток до ответа или `timeout`.
pub fn ask_consent(name: &str, timeout: Duration) -> ConsentAnswer {
    let Some(session) = own_session() else {
        tracing::warn!("consent: не удалось определить сеанс процесса, окно не показано");
        return ConsentAnswer::TimedOut;
    };
    if session_has_no_user(session) {
        tracing::info!("consent: в сеансе нет вошедшего пользователя, пускаем без вопроса");
        return ConsentAnswer::NobodyThere;
    }
    if input_desktop_is_not_default() {
        tracing::info!(
            "consent: экран блокировки/вход (рабочий стол не Default), пускаем без вопроса"
        );
        return ConsentAnswer::NobodyThere;
    }

    let title: Vec<u16> = TITLE.encode_utf16().collect();
    let text: Vec<u16> = message_text(name).encode_utf16().collect();
    // Для `WTSSendMessageW` длины -- в БАЙТАХ, без завершающего нуля.
    let title_bytes = (title.len() * 2) as u32;
    let text_bytes = (text.len() * 2) as u32;
    // Строки передаются с нуль-терминатором, длины считают без него.
    let mut title_z = title;
    title_z.push(0);
    let mut text_z = text;
    text_z.push(0);

    let mut response = MESSAGEBOX_RESULT(0);
    // Safety: оба буфера нуль-терминированы и живут до конца вызова; `response`
    // -- валидный out-параметр; `bwait = true` -- вызов ждёт ответа.
    let result = unsafe {
        WTSSendMessageW(
            None,
            session,
            PCWSTR(title_z.as_ptr()),
            title_bytes,
            PCWSTR(text_z.as_ptr()),
            text_bytes,
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            timeout.as_secs() as u32,
            &mut response,
            true,
        )
    };
    match result {
        Ok(()) => answer_from_response(response),
        Err(err) => {
            tracing::warn!(%err, "consent: WTSSendMessageW не удался, подключение отклонено");
            ConsentAnswer::TimedOut
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_codes_map_to_answers() {
        assert_eq!(answer_from_response(IDYES), ConsentAnswer::Allowed);
        assert_eq!(answer_from_response(IDNO), ConsentAnswer::Declined);
        assert_eq!(answer_from_response(IDTIMEOUT), ConsentAnswer::TimedOut);
    }

    #[test]
    fn text_names_the_user_and_the_timeout() {
        let text = message_text("Иван");
        assert!(text.contains("Иван"));
        assert!(text.contains("30 секунд"));
    }
}
