//! Фоновая перепроверка доменных учёток техподдержки (слайс AD, D94, AD-1b).
//!
//! Вход в AD долгоживущий (токен браузера), поэтому отзыв доступа идёт со
//! стороны каталога: раз в [`RECHECK_INTERVAL`] сервер служебной учёткой
//! спрашивает AD, включена ли учётка и состоит ли в группе техподдержки.
//! Нет -- все токены владельца удаляются, живые соединения получают
//! `SignedOut` (как при `RevokeBrowser` своего токена). Каталог не ответил --
//! ничего не отзываем (решение владельца: вошедшие продолжают работать).

use std::time::Duration;

use proto::signal::SignalMessage;

use crate::ad::{AdError, Directory, SharedDirectory};
use crate::db::{AdUserRow, Db};
use crate::ice::now_unix;
use crate::registry::Registry;

/// Как часто обходим доменных владельцев с токенами; первая проверка -- через
/// столько же после старта.
pub const RECHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Итог перепроверки одного владельца.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recheck {
    /// Учётка по-прежнему допущена, `last_check_at` обновлён.
    Allowed,
    /// Допуска нет: токены удалены, соединения обезличены.
    Revoked,
    /// Каталог не ответил: ничего не менялось.
    Unavailable,
    /// Ошибка БД (залогирована): ничего не гарантируется, проход идёт дальше.
    Failed,
}

/// Перепроверяет одного владельца (`user`) и применяет итог. Каталог
/// вызывается без мьютексов реестра и БД в руках.
pub async fn recheck_owner(
    db: &Db,
    registry: &Registry,
    directory: &dyn Directory,
    user: &AdUserRow,
    now: i64,
) -> Recheck {
    match directory.still_allowed(&user.guid).await {
        Ok(true) => match db.set_ad_check(&user.guid, now) {
            Ok(_) => Recheck::Allowed,
            Err(err) => {
                tracing::error!(?err, sam = %user.sam, "failed to record ad recheck");
                Recheck::Failed
            }
        },
        Ok(false) => match revoke_owner(db, registry, &user.owner_id) {
            Ok(removed) => {
                tracing::info!(
                    sam = %user.sam,
                    tokens = removed,
                    "ad access revoked: account is disabled or left the support group"
                );
                Recheck::Revoked
            }
            Err(err) => {
                tracing::error!(?err, sam = %user.sam, "failed to revoke ad owner");
                Recheck::Failed
            }
        },
        Err(AdError::Unavailable | AdError::Rejected) => Recheck::Unavailable,
    }
}

/// Удаляет все токены владельца и обезличивает его живые соединения: каждое
/// получает `SignedOut` (то же, что при `RevokeBrowser` своего токена) и
/// перестаёт получать push-`Devices`. Строка `ad_users` и сам владелец
/// остаются: вернут в группу -- войдёт снова тем же владельцем.
fn revoke_owner(db: &Db, registry: &Registry, owner_id: &str) -> anyhow::Result<usize> {
    let removed = db.delete_all_tokens(owner_id)?;
    for watcher in registry.owner_watchers(owner_id) {
        registry.watch_owner(&watcher, None);
        let _ = watcher.send(SignalMessage::SignedOut);
    }
    Ok(removed)
}

/// Что вышло за один проход.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassSummary {
    pub allowed: usize,
    pub revoked: usize,
    /// Проход прерван: каталог недоступен.
    pub aborted: bool,
}

/// Один проход по всем доменным владельцам с токенами. Каталог недоступен --
/// один `warn` и конец прохода (остальных не пробуем: он не ответит и им).
pub async fn recheck_pass(
    db: &Db,
    registry: &Registry,
    directory: &dyn Directory,
    now: i64,
) -> PassSummary {
    let mut summary = PassSummary::default();
    let users = match db.ad_users_with_tokens() {
        Ok(users) => users,
        Err(err) => {
            tracing::error!(?err, "failed to list ad users for recheck");
            return summary;
        }
    };
    for user in &users {
        match recheck_owner(db, registry, directory, user, now).await {
            Recheck::Allowed => summary.allowed += 1,
            Recheck::Revoked => summary.revoked += 1,
            Recheck::Failed => {}
            Recheck::Unavailable => {
                tracing::warn!("ad recheck aborted: domain controller unavailable, access kept");
                summary.aborted = true;
                break;
            }
        }
    }
    summary
}

/// Запускает перепроверку раз в [`RECHECK_INTERVAL`] (только в AD-режиме).
pub fn spawn_ad_recheck(
    db: Db,
    registry: Registry,
    directory: SharedDirectory,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + RECHECK_INTERVAL;
        let mut interval = tokio::time::interval_at(start, RECHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let summary = recheck_pass(&db, &registry, directory.as_ref(), now_unix() as i64).await;
            tracing::debug!(?summary, "ad recheck pass finished");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ad::fake::FakeDirectory;
    use crate::ad::AdUser;
    use crate::registry::Tx;

    fn user(guid: &str) -> Result<AdUser, AdError> {
        Ok(AdUser {
            guid: guid.to_string(),
            sam: guid.to_string(),
            display_name: None,
        })
    }

    /// Доменный владелец `guid` с одним токеном.
    fn ad_owner(db: &Db, guid: &str) -> String {
        let owner_id = format!("owner-{guid}");
        db.ad_login_owner(guid, guid, None, &owner_id, 10)
            .expect("ad owner");
        db.insert_token(
            &owner_id,
            &format!("tok-{guid}"),
            &format!("hash-{guid}"),
            "UA",
            10,
        )
        .expect("token");
        owner_id
    }

    fn row(db: &Db, guid: &str) -> AdUserRow {
        db.ad_users_with_tokens()
            .expect("rows")
            .into_iter()
            .find(|r| r.guid == guid)
            .expect("row")
    }

    #[tokio::test]
    async fn allowed_updates_last_check_and_keeps_tokens() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        let owner = ad_owner(&db, "g1");
        let fake = FakeDirectory::new(user("g1"));

        let outcome = recheck_owner(&db, &registry, fake.as_ref(), &row(&db, "g1"), 777).await;

        assert_eq!(outcome, Recheck::Allowed);
        assert_eq!(db.ad_last_check("g1").expect("check"), Some(777));
        assert_eq!(db.tokens_for_owner(&owner).expect("tokens").len(), 1);
    }

    #[tokio::test]
    async fn not_allowed_revokes_all_tokens_and_signs_out_live_connections() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        let owner = ad_owner(&db, "g1");
        db.insert_token(&owner, "tok2", "hash2", "UA2", 11)
            .expect("second token");
        let (tx, mut rx, _kill) = Tx::channel();
        registry.watch_owner(&tx, Some(&owner));
        let fake = FakeDirectory::new(user("g1"));
        fake.still
            .lock()
            .expect("fake")
            .insert("g1".to_string(), Ok(false));

        let outcome = recheck_owner(&db, &registry, fake.as_ref(), &row(&db, "g1"), 5).await;

        assert_eq!(outcome, Recheck::Revoked);
        assert!(db.tokens_for_owner(&owner).expect("tokens").is_empty());
        assert!(matches!(rx.try_recv(), Ok(SignalMessage::SignedOut)));
        assert!(
            registry.owner_watchers(&owner).is_empty(),
            "соединение больше не получает push владельца"
        );
        let kept = db.ad_user("g1").expect("row").expect("ad_users row stays");
        assert_eq!(kept.0, "g1");
        assert_eq!(db.ad_last_check("g1").expect("check"), None);
        assert!(db.ad_users_with_tokens().expect("rows").is_empty());
    }

    #[tokio::test]
    async fn unavailable_changes_nothing_and_aborts_the_pass() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        let first = ad_owner(&db, "g1");
        let second = ad_owner(&db, "g2");
        let (tx, mut rx, _kill) = Tx::channel();
        registry.watch_owner(&tx, Some(&first));
        let fake = FakeDirectory::new(user("g1"));
        {
            let mut still = fake.still.lock().expect("fake");
            still.insert("g1".to_string(), Err(AdError::Unavailable));
            still.insert("g2".to_string(), Ok(false));
        }

        let summary = recheck_pass(&db, &registry, fake.as_ref(), 9).await;

        assert_eq!(
            summary,
            PassSummary {
                allowed: 0,
                revoked: 0,
                aborted: true
            }
        );
        assert_eq!(db.tokens_for_owner(&first).expect("tokens").len(), 1);
        assert_eq!(db.tokens_for_owner(&second).expect("tokens").len(), 1);
        assert_eq!(db.ad_last_check("g1").expect("check"), None);
        assert!(rx.try_recv().is_err(), "соединению ничего не отправлено");
        assert_eq!(
            fake.still_calls.lock().expect("fake").len(),
            1,
            "после недоступности остальных не пробуем"
        );
    }

    #[tokio::test]
    async fn pass_checks_only_owners_with_tokens_and_counts_outcomes() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        ad_owner(&db, "g1");
        ad_owner(&db, "g2");
        // g3: учётка есть, токенов нет -- не проверяется.
        db.ad_login_owner("g3", "g3", None, "owner-g3", 10)
            .expect("no tokens");
        let fake = FakeDirectory::new(user("g1"));
        fake.still
            .lock()
            .expect("fake")
            .insert("g2".to_string(), Ok(false));

        let summary = recheck_pass(&db, &registry, fake.as_ref(), 42).await;

        assert_eq!(
            summary,
            PassSummary {
                allowed: 1,
                revoked: 1,
                aborted: false
            }
        );
        assert_eq!(
            *fake.still_calls.lock().expect("fake"),
            vec!["g1".to_string(), "g2".to_string()]
        );
        assert_eq!(db.ad_last_check("g1").expect("check"), Some(42));
        assert_eq!(db.ad_last_check("g3").expect("check"), None);
    }

    #[tokio::test]
    async fn revoked_owner_logs_in_again_as_the_same_owner() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        let owner = ad_owner(&db, "g1");
        let fake = FakeDirectory::new(user("g1"));
        fake.still
            .lock()
            .expect("fake")
            .insert("g1".to_string(), Ok(false));
        recheck_pass(&db, &registry, fake.as_ref(), 1).await;

        let (again, created) = db
            .ad_login_owner("g1", "g1", None, "other-id", 100)
            .expect("login");

        assert_eq!((again, created), (owner, false));
    }
}
