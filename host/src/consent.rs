//! Согласие пользователя ПК на сеанс (слайс AD, AD-4, D94): платформенно-
//! независимая часть. Сервер в AD-режиме с `RCDESK_AD_CONFIRM` шлёт
//! `PeerJoined.consent_from = Some(имя)`; хост перед сеансом показывает окно
//! «Разрешить подключение?» (`platform::consent::ask_consent`).
//!
//! Здесь: ответ окна, санитизация имени, решение «спрашивать или нет»
//! (повтор того же имени в течение [`REPEAT_WINDOW`] не спрашиваем -- иначе
//! автовосстановление сеанса браузером выкидывало бы окно каждый раз) и
//! `ConsentGate` -- то, что лежит в `HostContext` (вопрос внедряется,
//! в тестах подставляется фейк).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Сколько окно ждёт ответа пользователя.
pub const CONSENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Сколько после конца сеанса то же имя пускается без вопроса.
pub const REPEAT_WINDOW: Duration = Duration::from_secs(120);
/// Предел длины имени в окне (в символах).
const MAX_NAME_CHARS: usize = 64;

/// Ответ пользователя ПК.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentAnswer {
    /// Нажал «Разрешить».
    Allowed,
    /// Нажал «Нет»/«Отклонить» или закрыл окно.
    Declined,
    /// Не ответил за [`CONSENT_TIMEOUT`] (или окно показать не удалось).
    TimedOut,
    /// Спросить некого (экран блокировки, нет вошедшего пользователя, платформа
    /// без окна): сеанс пускается без вопроса.
    NobodyThere,
}

/// Имя для окна: без управляющих символов, не длиннее 64 символов.
pub fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        "неизвестный пользователь".to_string()
    } else {
        cleaned
    }
}

/// Запомненное разрешение: кому разрешено и когда закончился его сеанс.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub name: String,
    /// Сеанс, для которого получено разрешение.
    pub session_id: String,
    /// `None` -- сеанс идёт (или вот-вот стартует); `Some` -- момент конца
    /// (до старта сеанса -- момент выдачи разрешения).
    pub ended_at: Option<Instant>,
}

/// Спрашивать ли пользователя про `name`. Не спрашиваем, если то же имя уже
/// разрешено и его сеанс идёт либо закончился не более [`REPEAT_WINDOW`] назад.
pub fn needs_consent(grant: Option<&Grant>, name: &str, now: Instant) -> bool {
    let Some(grant) = grant else {
        return true;
    };
    if grant.name != name {
        return true;
    }
    match grant.ended_at {
        None => false,
        Some(ended) => now.saturating_duration_since(ended) > REPEAT_WINDOW,
    }
}

/// Вопрос пользователю ПК: `(имя, таймаут) -> ответ`. Блокирующий.
pub type AskConsent = Arc<dyn Fn(&str, Duration) -> ConsentAnswer + Send + Sync>;

type SharedGrant = Arc<Mutex<Option<Grant>>>;

/// Вопрос и память о разрешении (поле `HostContext::consent`).
pub struct ConsentGate {
    ask: AskConsent,
    grant: SharedGrant,
}

impl ConsentGate {
    /// Настоящее окно платформы.
    pub fn platform() -> Self {
        Self::with_ask(Arc::new(crate::platform::consent::ask_consent))
    }

    /// Свой вопрос (тесты).
    pub fn with_ask(ask: AskConsent) -> Self {
        Self {
            ask,
            grant: Arc::new(Mutex::new(None)),
        }
    }

    pub fn ask_fn(&self) -> AskConsent {
        Arc::clone(&self.ask)
    }

    /// Нужно ли спрашивать про `name` сейчас.
    pub fn needs(&self, name: &str) -> bool {
        let grant = self.grant.lock().unwrap_or_else(|p| p.into_inner());
        needs_consent(grant.as_ref(), name, Instant::now())
    }

    /// Запоминает разрешение `name` для сеанса `session_id`.
    pub fn allow(&self, name: &str, session_id: &str) {
        let mut grant = self.grant.lock().unwrap_or_else(|p| p.into_inner());
        *grant = Some(Grant {
            name: name.to_string(),
            session_id: session_id.to_string(),
            ended_at: Some(Instant::now()),
        });
    }

    /// Сторож сеанса `session_id`: пока жив -- разрешение «идёт», при `Drop`
    /// стартует окно повтора. `None`, если для этого сеанса разрешения нет
    /// (старый сервер, режим без окна).
    pub fn guard_for(&self, session_id: &str) -> Option<GrantGuard> {
        let mut grant = self.grant.lock().unwrap_or_else(|p| p.into_inner());
        match grant.as_mut() {
            Some(g) if g.session_id == session_id => {
                g.ended_at = None;
                Some(GrantGuard {
                    grant: Arc::clone(&self.grant),
                    session_id: session_id.to_string(),
                })
            }
            _ => None,
        }
    }
}

/// Живёт внутри `ActiveSession`; при падении сеанса отмечает его конец.
pub struct GrantGuard {
    grant: SharedGrant,
    session_id: String,
}

impl Drop for GrantGuard {
    fn drop(&mut self) {
        let mut grant = self.grant.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(g) = grant.as_mut().filter(|g| g.session_id == self.session_id) {
            g.ended_at = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(name: &str, ended_at: Option<Instant>) -> Grant {
        Grant {
            name: name.to_string(),
            session_id: "s".to_string(),
            ended_at,
        }
    }

    #[test]
    fn asks_when_nobody_was_allowed_yet() {
        assert!(needs_consent(None, "Иван", Instant::now()));
    }

    #[test]
    fn does_not_ask_while_the_same_name_has_a_live_session() {
        let g = grant("Иван", None);
        assert!(!needs_consent(Some(&g), "Иван", Instant::now()));
    }

    #[test]
    fn asks_for_another_name_even_during_a_live_session() {
        let g = grant("Иван", None);
        assert!(needs_consent(Some(&g), "Пётр", Instant::now()));
    }

    #[test]
    fn does_not_ask_within_120_seconds_after_the_session_ended() {
        let now = Instant::now();
        let g = grant("Иван", Some(now - Duration::from_secs(119)));
        assert!(!needs_consent(Some(&g), "Иван", now));
        let g = grant("Иван", Some(now - Duration::from_secs(120)));
        assert!(!needs_consent(Some(&g), "Иван", now));
    }

    #[test]
    fn asks_again_after_120_seconds() {
        let now = Instant::now();
        let g = grant("Иван", Some(now - Duration::from_secs(121)));
        assert!(needs_consent(Some(&g), "Иван", now));
    }

    #[test]
    fn sanitize_strips_control_chars_and_truncates() {
        assert_eq!(sanitize_name("Ив\u{0}ан\n\t Петров\u{7}"), "Иван Петров");
        let long = "я".repeat(100);
        assert_eq!(sanitize_name(&long).chars().count(), 64);
        assert_eq!(sanitize_name("\n\r"), "неизвестный пользователь");
    }

    #[test]
    fn guard_marks_the_end_of_the_session_and_ignores_other_sessions() {
        let gate = ConsentGate::with_ask(Arc::new(|_, _| ConsentAnswer::Allowed));
        gate.allow("Иван", "s1");
        let guard = gate.guard_for("s1").expect("guard for the granted session");
        assert!(gate.guard_for("s2").is_none());
        // Сеанс идёт -- не спрашиваем.
        assert!(!gate.needs("Иван"));
        // Новое разрешение для другого сеанса: старый сторож его не трогает.
        gate.allow("Пётр", "s2");
        drop(guard);
        let g = gate.grant.lock().unwrap().clone().expect("grant");
        assert_eq!(g.name, "Пётр");
        // allow() ставит момент выдачи: окно повтора уже идёт.
        assert!(g.ended_at.is_some());
    }

    #[test]
    fn dropping_the_guard_starts_the_repeat_window() {
        let gate = ConsentGate::with_ask(Arc::new(|_, _| ConsentAnswer::Allowed));
        gate.allow("Иван", "s1");
        let guard = gate.guard_for("s1").expect("guard");
        assert!(gate
            .grant
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .ended_at
            .is_none());
        drop(guard);
        assert!(gate
            .grant
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .ended_at
            .is_some());
        assert!(!gate.needs("Иван"));
    }
}
