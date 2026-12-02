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
use crate::ws::{end_session_logged, notify_device_owners};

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

/// Удаляет все токены владельца, обрывает его идущие сеансы и обезличивает
/// живые соединения. Сеанс принадлежит владельцу, если его клиентское
/// соединение -- наблюдатель владельца (`owner_watchers`): именно оно
/// авторизовано его токеном. Как при `Bye` клиента: хост получает `Bye`,
/// строка `sessions` закрывается с `end_reason = 'revoked'`; клиент получает
/// `Bye` (как при `Bye` хоста) и затем `SignedOut`. Строка `ad_users` и сам
/// владелец остаются: вернут в группу -- войдёт снова тем же владельцем.
fn revoke_owner(db: &Db, registry: &Registry, owner_id: &str) -> anyhow::Result<usize> {
    let removed = db.delete_all_tokens(owner_id)?;
    let mut freed_hosts = Vec::new();
    for watcher in registry.owner_watchers(owner_id) {
        for (session_id, host_id, host_tx) in registry.end_client_sessions(&watcher) {
            tracing::info!(%session_id, "session ended: ad access revoked");
            end_session_logged(db, &session_id, "revoked");
            let _ = host_tx.send(SignalMessage::Bye {
                session_id: session_id.clone(),
                reason: None,
            });
            let _ = watcher.send(SignalMessage::Bye {
                session_id,
                reason: None,
            });
            freed_hosts.push(host_id);
        }
        registry.watch_owner(&watcher, None);
        let _ = watcher.send(SignalMessage::SignedOut);
    }
    for host_id in freed_hosts {
        notify_device_owners(db, registry, &host_id);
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

    /// Хост `host_id` в сеансе с клиентом `client`; в журнале открытая строка.
    fn open_session(
        db: &Db,
        registry: &Registry,
        owner: &str,
        host_id: &str,
        client: &Tx,
    ) -> (String, tokio::sync::mpsc::Receiver<SignalMessage>) {
        let (host_tx, host_rx, _kill) = Tx::channel();
        registry.register_host(
            host_id.to_string(),
            host_id.to_string(),
            host_tx,
            None,
            false,
        );
        let (session_id, _, _) = registry
            .join_by_host_id(host_id, client.clone())
            .expect("join");
        db.insert_session(&session_id, host_id, Some(owner), "device", "UA", 20)
            .expect("session row");
        (session_id, host_rx)
    }

    fn denied(guid: &str) -> std::sync::Arc<FakeDirectory> {
        let fake = FakeDirectory::new(user(guid));
        fake.still
            .lock()
            .expect("fake")
            .insert(guid.to_string(), Ok(false));
        fake
    }

    #[tokio::test]
    async fn revoke_ends_owner_sessions_only() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        let owner = ad_owner(&db, "g1");
        let other = ad_owner(&db, "g2");
        let (client, mut client_rx, _k1) = Tx::channel();
        registry.watch_owner(&client, Some(&owner));
        let (sid, mut host_rx) = open_session(&db, &registry, &owner, "h1", &client);
        let (other_client, mut other_rx, _k2) = Tx::channel();
        registry.watch_owner(&other_client, Some(&other));
        let (other_sid, mut other_host_rx) =
            open_session(&db, &registry, &other, "h2", &other_client);
        let fake = denied("g1");

        let outcome = recheck_owner(&db, &registry, fake.as_ref(), &row(&db, "g1"), 5).await;

        assert_eq!(outcome, Recheck::Revoked);
        match host_rx.try_recv() {
            Ok(SignalMessage::Bye { session_id, reason }) => {
                assert_eq!((session_id, reason), (sid.clone(), None));
            }
            other => panic!("host expected Bye, got {other:?}"),
        }
        assert!(matches!(
            client_rx.try_recv(),
            Ok(SignalMessage::Bye { session_id, .. }) if session_id == sid
        ));
        assert!(matches!(client_rx.try_recv(), Ok(SignalMessage::SignedOut)));
        assert_eq!(registry.host_presence("h1"), Some(false), "хост свободен");
        let closed = db.session(&sid).expect("q").expect("row");
        assert_eq!(closed.end_reason.as_deref(), Some("revoked"));
        assert!(closed.ended_at.is_some());

        assert_eq!(registry.host_presence("h2"), Some(true), "чужой сеанс жив");
        let alive = db.session(&other_sid).expect("q").expect("row");
        assert_eq!(alive.ended_at, None);
        assert!(other_rx.try_recv().is_err());
        assert!(other_host_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn unavailable_keeps_the_session_alive() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        let owner = ad_owner(&db, "g1");
        let (client, mut client_rx, _k) = Tx::channel();
        registry.watch_owner(&client, Some(&owner));
        let (sid, mut host_rx) = open_session(&db, &registry, &owner, "h1", &client);
        let fake = FakeDirectory::new(user("g1"));
        fake.still
            .lock()
            .expect("fake")
            .insert("g1".to_string(), Err(AdError::Unavailable));

        let outcome = recheck_owner(&db, &registry, fake.as_ref(), &row(&db, "g1"), 5).await;

        assert_eq!(outcome, Recheck::Unavailable);
        assert_eq!(registry.host_presence("h1"), Some(true));
        assert_eq!(db.session(&sid).expect("q").expect("row").ended_at, None);
        assert!(host_rx.try_recv().is_err());
        assert!(client_rx.try_recv().is_err());
    }
}
