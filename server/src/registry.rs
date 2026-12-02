//! In-memory signaling state: hosts, PIN index, active sessions.
//!
//! Guarded by `std::sync::Mutex` rather than `tokio::sync::Mutex`: every
//! critical section below is a short, synchronous map mutation with no
//! `.await` held across the lock, so the async-aware mutex would only add
//! overhead without any benefit (see the tokio docs on when to prefer a std
//! mutex in async code).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use proto::signal::SignalMessage;
use rand::RngExt;
use tokio::sync::{mpsc, watch};

/// Размер исходящей очереди одного соединения (B1). Легитимный всплеск — это
/// десятки ICE-кандидатов; 256 оставляет запас на случай, когда writer-задача
/// ненадолго голодает (в CI на однопоточном рантайме 64 переполнялись
/// ответами `not in session` на флуд, и рубильник закрывал здоровое
/// соединение). Худший случай памяти — 256 × 64 КиБ на соединение, и только
/// пока пир не читает: дальше `WRITE_TIMEOUT` его закрывает.
pub const OUTBOUND_QUEUE: usize = 256;

/// Ошибка отправки в `Tx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// Очередь переполнена: пир не читает сокет, соединение убито.
    Full,
    /// Получатель (writer-задача) уже закрыт.
    Closed,
}

/// «Рубильник» соединения: им writer-задача закрывает соединение, не держа
/// клон `Tx` (иначе канал никогда не закроется).
pub struct KillSwitch(watch::Sender<bool>);

impl KillSwitch {
    pub fn kill(&self) {
        self.0.send_replace(true);
    }
}

/// Исходящая очередь одного соединения (B1): bounded-канал на OUTBOUND_QUEUE
/// сообщений + «рубильник», которым любой держатель Tx может закрыть это
/// соединение (пир не читает сокет -> очередь переполнилась).
#[derive(Clone)]
pub struct Tx {
    sender: mpsc::Sender<SignalMessage>,
    kill: watch::Sender<bool>,
}

impl std::fmt::Debug for Tx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tx").finish_non_exhaustive()
    }
}

impl Tx {
    pub fn channel() -> (Tx, mpsc::Receiver<SignalMessage>, KillSwitch) {
        let (sender, receiver) = mpsc::channel(OUTBOUND_QUEUE);
        let (kill, _) = watch::channel(false);
        (
            Tx {
                sender,
                kill: kill.clone(),
            },
            receiver,
            KillSwitch(kill),
        )
    }

    /// Неблокирующая отправка. При переполнении очереди убивает соединение.
    pub fn send(&self, msg: SignalMessage) -> Result<(), SendError> {
        match self.sender.try_send(msg) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("outbound queue full, closing connection");
                self.kill.send_replace(true);
                Err(SendError::Full)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SendError::Closed),
        }
    }

    pub fn same_channel(&self, other: &Tx) -> bool {
        self.sender.same_channel(&other.sender)
    }

    /// Завершается, когда соединение убито (сразу, если уже убито).
    pub async fn killed(&self) {
        let mut rx = self.kill.subscribe();
        let _ = rx.wait_for(|k| *k).await;
    }
}

/// Свободный PIN, не занятый ни одним хостом.
fn unique_pin(inner: &Inner) -> String {
    loop {
        let candidate = random_pin();
        if !inner.pin_to_host.contains_key(&candidate) {
            return candidate;
        }
    }
}

/// Заменяет PIN хоста на новый уникальный (индекс и `HostEntry`).
/// Хост `host_id` обязан существовать.
fn rotate_pin(inner: &mut Inner, host_id: &str, now: Instant) -> String {
    let new_pin = unique_pin(inner);
    let host = inner.hosts.get_mut(host_id).expect("host present");
    let old_pin = std::mem::replace(&mut host.pin, new_pin.clone());
    host.pin_issued_at = now;
    inner.pin_to_host.remove(&old_pin);
    inner
        .pin_to_host
        .insert(new_pin.clone(), host_id.to_string());
    new_pin
}

const ID_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
const ID_LEN: usize = 16;
const PIN_LEN: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinError {
    UnknownPin,
    HostBusy,
    /// `join_by_host_id` (slice 3.1): no host is currently registered under
    /// that `host_id`.
    HostOffline,
    /// B4: this client connection already has a session; one client holds
    /// at most one session at a time.
    AlreadyInSession,
}

impl JoinError {
    pub fn message(self) -> &'static str {
        match self {
            JoinError::UnknownPin => "unknown pin",
            JoinError::HostBusy => "host busy",
            JoinError::HostOffline => "device offline",
            JoinError::AlreadyInSession => "already in session",
        }
    }
}

struct HostEntry {
    name: String,
    pin: String,
    tx: Tx,
    session_id: Option<String>,
    /// D44: когда выдан текущий PIN (для TTL).
    pin_issued_at: Instant,
    /// D44: хост умеет принимать `PinChanged`; только ему PIN ротируется.
    pin_rotation: bool,
}

struct SessionEntry {
    host_id: String,
    host_tx: Tx,
    client_tx: Tx,
}

#[derive(Default)]
struct Inner {
    hosts: HashMap<String, HostEntry>,
    pin_to_host: HashMap<String, String>,
    sessions: HashMap<String, SessionEntry>,
    /// D34: клиентские соединения и владелец, чей список устройств они
    /// показывают (получатели push-`Devices` при смене присутствия).
    watchers: Vec<(Tx, String)>,
    /// Слайс W: когда в последний раз пытались включить устройство
    /// (ограничение частоты `WakeDevice`).
    wake_attempts: HashMap<String, Instant>,
    /// D85: последний опрос роутера-будильника (монотонное и unix-время).
    router_polls: HashMap<String, (Instant, i64)>,
    /// D85: MAC, ожидающие выдачи роутеру при следующем опросе.
    router_queue: HashMap<String, Vec<(String, Instant)>>,
}

/// D85: роутер онлайн, если опрашивал не дольше этого назад.
pub const ROUTER_ONLINE_SECS: u64 = 30;
/// D85: сколько живёт MAC в очереди роутера.
pub const ROUTER_QUEUE_TTL_SECS: u64 = 60;

#[derive(Clone, Default)]
pub struct Registry {
    inner: Arc<Mutex<Inner>>,
}

/// The old connection of the same device, displaced by a new registration
/// under the same `host_id` (slice 3.1: `host_id` is now the device's
/// persistent id, so a reconnecting host -- e.g. after 2.6a's backoff,
/// before the server notices the old socket is dead -- registers again
/// under an id that's still "live"). The caller (`ws.rs`) uses `host_tx` to
/// tell the old connection it's been replaced. `session`, if the old
/// connection was in one, is returned so the caller can log it -- the P2P
/// session itself is left alone (slice 3.5a: no `Bye` on signaling loss).
pub struct Displaced {
    pub host_tx: Tx,
    pub session: Option<(String, Tx)>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a host under the given `host_id` (slice 3.1: the caller --
    /// `devices::authenticate` via `ws.rs` -- decides this, it's no longer
    /// generated here). If `host_id` is already registered to a live
    /// connection, that connection is displaced: its session (if any) is
    /// closed and its `tx`/session info is returned in `Displaced` so the
    /// caller can notify it. A fresh PIN is generated either way.
    ///
    /// `session_id` (slice 3.2a/D35) is the still-live P2P session the host
    /// reports having, if any (`HostRegister.session_id`, set when the host
    /// reconnects to signaling while a session survives the gap -- slice
    /// 3.5a). Three cases:
    /// - `Some(sid)` and the server still has a `SessionEntry` for `sid`
    ///   under this exact `host_id` (the typical case: the old connection
    ///   for this `host_id` is the one being displaced right here, its
    ///   socket just hadn't been noticed dead yet) -- the session is
    ///   re-attached: kept in `inner.sessions`, just re-pointed at the new
    ///   `tx`, and `Displaced.session` comes back `None` since nothing was
    ///   actually lost.
    /// - `Some(sid)` but the server doesn't know `sid` under this `host_id`
    ///   (an expired signaling-only session, or an id that happens to belong
    ///   to a *different* host_id) -- the new `HostEntry` still records
    ///   `session_id: Some(sid)`, "detached": `host_presence` reports busy,
    ///   `join`/`join_by_host_id` refuse new joins, but there's no
    ///   `SessionEntry` (and, in the foreign-id case, that other host_id's
    ///   own session is left untouched) -- only the host's own `Bye` for
    ///   `sid` (`close_session_by_host`) frees it. In the foreign-id case
    ///   the other host's session is not touched either on re-registration
    ///   or on disconnect.
    /// - `None` -- unchanged from before 3.2a: the new registration starts
    ///   with no session.
    pub fn register_host(
        &self,
        host_id: String,
        name: String,
        tx: Tx,
        session_id: Option<String>,
        pin_rotation: bool,
    ) -> (String, Option<Displaced>) {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");

        let old = inner.hosts.remove(&host_id);
        if let Some(old) = &old {
            inner.pin_to_host.remove(&old.pin);
        }

        let reattach = session_id.as_ref().is_some_and(|sid| {
            inner
                .sessions
                .get(sid)
                .is_some_and(|session| session.host_id == host_id)
        });
        if reattach {
            let sid = session_id.as_ref().expect("reattach implies Some(sid)");
            if let Some(session) = inner.sessions.get_mut(sid) {
                session.host_tx = tx.clone();
            }
        }

        let displaced = old.map(|old| {
            let session = if reattach {
                // The old connection's session lives on, re-attached to the
                // new one above -- nothing was actually lost.
                None
            } else {
                old.session_id.and_then(|old_sid| {
                    // A detached session id may name another host's live
                    // session: only remove what this host_id owns.
                    if !inner
                        .sessions
                        .get(&old_sid)
                        .is_some_and(|s| s.host_id == host_id)
                    {
                        return None;
                    }
                    inner
                        .sessions
                        .remove(&old_sid)
                        .map(|s| (old_sid, s.client_tx))
                })
            };
            Displaced {
                host_tx: old.tx,
                session,
            }
        });

        let pin = unique_pin(&inner);

        inner.pin_to_host.insert(pin.clone(), host_id.clone());
        inner.hosts.insert(
            host_id,
            HostEntry {
                name,
                pin: pin.clone(),
                tx,
                session_id,
                pin_issued_at: Instant::now(),
                pin_rotation,
            },
        );

        (pin, displaced)
    }

    /// Ids of all currently registered (online) hosts.
    pub fn online_host_ids(&self) -> Vec<String> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner.hosts.keys().cloned().collect()
    }

    /// Ids of sessions that exist right now (A3: `AdminSession.active`):
    /// live session entries plus sessions a re-registered host reports.
    pub fn active_session_ids(&self) -> std::collections::HashSet<String> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        let mut ids: std::collections::HashSet<String> = inner.sessions.keys().cloned().collect();
        ids.extend(
            inner
                .hosts
                .values()
                .filter_map(|host| host.session_id.clone()),
        );
        ids
    }

    /// Whether the registry mutex is usable (not poisoned); for `/healthz`.
    pub fn is_healthy(&self) -> bool {
        self.inner.lock().is_ok()
    }

    /// S-8: `true`, если `tx` всё ещё владеет регистрацией `host_id`
    /// (вытесненное повторной регистрацией соединение получает `false`).
    pub fn is_current_host(&self, host_id: &str, tx: &Tx) -> bool {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner
            .hosts
            .get(host_id)
            .is_some_and(|host| host.tx.same_channel(tx))
    }

    /// Removes a host on disconnect, but only if `tx` is still the
    /// connection that owns `host_id` (`same_channel`) -- a displaced
    /// connection's own disconnect (it was already removed from the
    /// registry by `register_host`) must not tear down whatever new
    /// connection has since taken over `host_id`. If the host had an active
    /// session, returns that session's id and the client's tx for the
    /// caller to log (slice 3.5a: the P2P session itself is left running,
    /// no `Bye` is sent for a signaling-only disconnect).
    pub fn unregister_host(&self, host_id: &str, tx: &Tx) -> Option<(String, Tx)> {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        if !inner
            .hosts
            .get(host_id)
            .is_some_and(|host| host.tx.same_channel(tx))
        {
            return None;
        }
        let host = inner.hosts.remove(host_id)?;
        inner.pin_to_host.remove(&host.pin);

        // Slice 3.2a/D35: `session_id` may be "detached" -- reported by the
        // host at registration (`register_host`) but never actually backed
        // by a `SessionEntry` here, or one that belongs to a *different*
        // host_id (a foreign session id the departing host happened to
        // claim). Either way there's nothing of this host_id's own to
        // remove; `?` below returns `None` for both, same as the
        // no-session case.
        let session_id = host.session_id?;
        let owns_session = inner
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.host_id == host_id);
        if !owns_session {
            return None;
        }
        inner
            .sessions
            .remove(&session_id)
            .map(|s| (session_id, s.client_tx))
    }

    /// A client joins a host by PIN. Returns the new session id, the host's
    /// `host_id` (slice 3.1: so the caller can link the device to a known
    /// owner), the host's display name, and the host's tx (so the caller can
    /// notify it with `PeerJoined`). Resolves `pin` to a `host_id` in its own
    /// short critical section, then delegates the rest to `join_by_host_id`
    /// -- the two can't share one critical section since both take the same
    /// `Mutex`.
    ///
    /// D44: для хоста с `pin_rotation` PIN старше `pin_ttl` (на момент `now`)
    /// считается неизвестным, а после успешного входа хосту выдаётся новый
    /// PIN -- он возвращается последним элементом (`Some` только при ротации).
    pub fn join(
        &self,
        pin: &str,
        client_tx: Tx,
        pin_ttl: Duration,
        now: Instant,
    ) -> Result<(String, String, String, Tx, Option<String>), JoinError> {
        let host_id = {
            let inner = self.inner.lock().expect("registry mutex poisoned");
            let host_id = inner
                .pin_to_host
                .get(pin)
                .cloned()
                .ok_or(JoinError::UnknownPin)?;
            let expired = inner.hosts.get(&host_id).is_some_and(|host| {
                host.pin_rotation && now.saturating_duration_since(host.pin_issued_at) >= pin_ttl
            });
            if expired {
                return Err(JoinError::UnknownPin);
            }
            host_id
        };

        let (session_id, host_name, host_tx) =
            self.join_by_host_id(&host_id, client_tx)
                .map_err(|err| match err {
                    // `host_id` was just resolved from a live `pin_to_host`
                    // entry; if the host has since disconnected in the tiny
                    // window before we re-took the lock, that's still "this pin
                    // doesn't lead anywhere" from the PIN-joining caller's point
                    // of view, not a caller-visible `HostOffline` (a PIN joiner
                    // doesn't know about `host_id`s).
                    JoinError::HostOffline => JoinError::UnknownPin,
                    other => other,
                })?;

        // Третья короткая секция: ротация, только если хост всё ещё тот же
        // (то же соединение) и умеет `PinChanged`.
        let new_pin = {
            let mut inner = self.inner.lock().expect("registry mutex poisoned");
            let same = inner
                .hosts
                .get(&host_id)
                .is_some_and(|host| host.pin_rotation && host.tx.same_channel(&host_tx));
            if same {
                Some(rotate_pin(&mut inner, &host_id, now))
            } else {
                None
            }
        };

        Ok((session_id, host_id, host_name, host_tx, new_pin))
    }

    /// D44: выдаёт новый PIN каждому хосту с `pin_rotation`, чей PIN старше
    /// `pin_ttl`; возвращает `(tx хоста, новый PIN)` для рассылки `PinChanged`.
    /// Хосты без флага не трогаются; хост в сеансе ротируется так же.
    pub fn rotate_expired_pins(&self, now: Instant, pin_ttl: Duration) -> Vec<(Tx, String)> {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        let expired: Vec<String> = inner
            .hosts
            .iter()
            .filter(|(_, host)| {
                host.pin_rotation && now.saturating_duration_since(host.pin_issued_at) >= pin_ttl
            })
            .map(|(id, _)| id.clone())
            .collect();
        expired
            .into_iter()
            .map(|host_id| {
                let pin = rotate_pin(&mut inner, &host_id, now);
                let tx = inner.hosts[&host_id].tx.clone();
                (tx, pin)
            })
            .collect()
    }

    /// A client joins a specific device by `host_id`, without a PIN (slice
    /// 3.1: `ConnectDevice`, once the client is authenticated and the device
    /// is confirmed linked to it). Returns the same triple as `join` minus
    /// `host_id` (the caller already has it). `HostOffline` if no host is
    /// currently registered under that id, `HostBusy` if it already has an
    /// active session. `AlreadyInSession` if this client connection already holds
    /// a session (checked first).
    pub fn join_by_host_id(
        &self,
        host_id: &str,
        client_tx: Tx,
    ) -> Result<(String, String, Tx), JoinError> {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");

        let host = inner.hosts.get(host_id).ok_or(JoinError::HostOffline)?;
        if inner
            .sessions
            .values()
            .any(|s| s.client_tx.same_channel(&client_tx))
        {
            return Err(JoinError::AlreadyInSession);
        }
        if host.session_id.is_some() {
            return Err(JoinError::HostBusy);
        }

        let session_id = loop {
            let candidate = random_id();
            if !inner.sessions.contains_key(&candidate) {
                break candidate;
            }
        };

        let host_tx = host.tx.clone();
        let host_name = host.name.clone();

        inner.sessions.insert(
            session_id.clone(),
            SessionEntry {
                host_id: host_id.to_string(),
                host_tx: host_tx.clone(),
                client_tx,
            },
        );
        inner
            .hosts
            .get_mut(host_id)
            .expect("host still present")
            .session_id = Some(session_id.clone());

        Ok((session_id, host_name, host_tx))
    }

    /// Presence of a registered device (slice 3.1, used to fill
    /// `DeviceEntry.online`/`.busy`): `None` if it isn't currently
    /// connected, `Some(busy)` if it is, where `busy` is whether it has an
    /// active session.
    pub fn host_presence(&self, host_id: &str) -> Option<bool> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner
            .hosts
            .get(host_id)
            .map(|host| host.session_id.is_some())
    }

    /// Слайс W: канал онлайн-хоста (для `SendWake`); `None`, если оффлайн.
    pub fn host_tx(&self, host_id: &str) -> Option<Tx> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner.hosts.get(host_id).map(|host| host.tx.clone())
    }

    /// Слайс W: можно ли сейчас пытаться включить `device_id` -- не чаще
    /// раза в `cooldown`. Разрешённая попытка запоминается; устаревшие записи
    /// удаляются.
    pub fn wake_attempt_allowed(&self, device_id: &str, now: Instant, cooldown: Duration) -> bool {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        inner
            .wake_attempts
            .retain(|_, at| now.saturating_duration_since(*at) < cooldown);
        if inner.wake_attempts.contains_key(device_id) {
            return false;
        }
        inner.wake_attempts.insert(device_id.to_string(), now);
        true
    }

    /// D85: запоминает опрос роутера. `true`, если до этого он был не онлайн
    /// (впервые или прошлый опрос старше `ROUTER_ONLINE_SECS`).
    pub fn router_polled(&self, wake_id: &str, now: Instant) -> bool {
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        let was_online = inner
            .router_polls
            .get(wake_id)
            .is_some_and(|(at, _)| Self::fresh(*at, now));
        inner.router_polls.insert(wake_id.to_string(), (now, unix));
        !was_online
    }

    fn fresh(polled_at: Instant, now: Instant) -> bool {
        now.saturating_duration_since(polled_at) < Duration::from_secs(ROUTER_ONLINE_SECS)
    }

    /// D85: опрос роутера не старше `ROUTER_ONLINE_SECS`.
    pub fn router_online(&self, wake_id: &str, now: Instant) -> bool {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner
            .router_polls
            .get(wake_id)
            .is_some_and(|(at, _)| Self::fresh(*at, now))
    }

    /// D85: unix-время последнего опроса роутера (для `last_seen_at`).
    pub fn router_last_poll_unix(&self, wake_id: &str) -> Option<i64> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner.router_polls.get(wake_id).map(|(_, unix)| *unix)
    }

    /// D85: ставит MAC в очередь роутера (без дублей среди живых записей).
    pub fn enqueue_router_wake(&self, wake_id: &str, macs: &[String], now: Instant) {
        let ttl = Duration::from_secs(ROUTER_QUEUE_TTL_SECS);
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        let queue = inner.router_queue.entry(wake_id.to_string()).or_default();
        queue.retain(|(_, at)| now.saturating_duration_since(*at) < ttl);
        for mac in macs {
            if !queue.iter().any(|(m, _)| m == mac) {
                queue.push((mac.clone(), now));
            }
        }
    }

    /// D85: отдаёт и чистит очередь роутера; записи старше
    /// `ROUTER_QUEUE_TTL_SECS` отбрасываются.
    pub fn drain_router_wakes(&self, wake_id: &str, now: Instant) -> Vec<String> {
        let ttl = Duration::from_secs(ROUTER_QUEUE_TTL_SECS);
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        inner
            .router_queue
            .remove(wake_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, at)| now.saturating_duration_since(*at) < ttl)
            .map(|(mac, _)| mac)
            .collect()
    }

    /// D85: забывает опрос и очередь удалённого роутера.
    pub fn forget_router(&self, wake_id: &str) {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        inner.router_polls.remove(wake_id);
        inner.router_queue.remove(wake_id);
    }

    /// Looks up the client tx for a session, validating that `host_id` is
    /// currently the host of `session_id`. The extra `s.host_id == host_id`
    /// filter (slice 3.2a/D35) matters once `register_host` can leave a
    /// `HostEntry.session_id` pointing at a `session_id` that's either
    /// unknown to `inner.sessions` or that belongs to a *different*
    /// host_id ("detached" -- see `register_host`'s doc comment): without
    /// it, this would incorrectly hand back another host's live session.
    pub fn peer_tx_for_host(&self, host_id: &str, session_id: &str) -> Option<Tx> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        let host = inner.hosts.get(host_id)?;
        if host.session_id.as_deref() != Some(session_id) {
            return None;
        }
        inner
            .sessions
            .get(session_id)
            .filter(|s| s.host_id == host_id)
            .map(|s| s.client_tx.clone())
    }

    /// Looks up the host tx for a session, validating that `client_tx` is the
    /// registered client of `session_id` (via channel identity).
    pub fn peer_tx_for_client(&self, session_id: &str, client_tx: &Tx) -> Option<Tx> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        let session = inner.sessions.get(session_id)?;
        if !session.client_tx.same_channel(client_tx) {
            return None;
        }
        Some(session.host_tx.clone())
    }

    /// Ends a session initiated by the host side (explicit `Bye`), freeing
    /// the host for a new session. `None` means `host_id` isn't registered,
    /// or isn't currently attached to `session_id` at all (nothing to free).
    /// Otherwise `Some`, wrapping the client's tx to notify -- `Some(None)`
    /// for a "detached" session (slice 3.2a/D35: `session_id` came from the
    /// host's own `HostRegister` at registration and the server never had a
    /// matching `SessionEntry` for it under this host_id, so there's no
    /// client on the other end to tell), `Some(Some(tx))` for a session the
    /// server actually has on record.
    pub fn close_session_by_host(&self, host_id: &str, session_id: &str) -> Option<Option<Tx>> {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        let host = inner.hosts.get(host_id)?;
        if host.session_id.as_deref() != Some(session_id) {
            return None;
        }
        let owns_session = inner
            .sessions
            .get(session_id)
            .is_some_and(|s| s.host_id == host_id);
        let client_tx = if owns_session {
            inner.sessions.remove(session_id).map(|s| s.client_tx)
        } else {
            None
        };
        inner
            .hosts
            .get_mut(host_id)
            .expect("host still present")
            .session_id = None;
        Some(client_tx)
    }

    /// Ends a session initiated by the client side (explicit `Bye`, or the
    /// client disconnecting), freeing the host for a new session. Returns
    /// the host's tx to notify.
    pub fn close_session_by_client(&self, session_id: &str, client_tx: &Tx) -> Option<Tx> {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        let session = inner.sessions.get(session_id)?;
        if !session.client_tx.same_channel(client_tx) {
            return None;
        }
        let session = inner.sessions.remove(session_id)?;
        if let Some(host) = inner.hosts.get_mut(&session.host_id) {
            host.session_id = None;
        }
        Some(session.host_tx)
    }

    /// AD-1c: закрывает все сеансы клиентского соединения `client_tx` и
    /// возвращает `(session_id, host_id, host_tx)` каждого: хосты свободны.
    /// В отличие от `disconnect_client`, вызывающий сам шлёт `Bye` обеим
    /// сторонам (принудительный конец сеанса, а не потеря сигналинга).
    pub fn end_client_sessions(&self, client_tx: &Tx) -> Vec<(String, String, Tx)> {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        let session_ids: Vec<String> = inner
            .sessions
            .iter()
            .filter(|(_, s)| s.client_tx.same_channel(client_tx))
            .map(|(id, _)| id.clone())
            .collect();
        let mut ended = Vec::with_capacity(session_ids.len());
        for session_id in session_ids {
            if let Some(session) = inner.sessions.remove(&session_id) {
                if let Some(host) = inner.hosts.get_mut(&session.host_id) {
                    host.session_id = None;
                }
                ended.push((session_id, session.host_id, session.host_tx));
            }
        }
        ended
    }

    /// D34: хост сеанса клиента (до закрытия сеанса), чтобы уведомить
    /// владельцев устройства о смене занятости.
    pub fn session_host_id(&self, session_id: &str, client_tx: &Tx) -> Option<String> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        let session = inner.sessions.get(session_id)?;
        session
            .client_tx
            .same_channel(client_tx)
            .then(|| session.host_id.clone())
    }

    /// D34: хосты всех сеансов клиентского соединения (до `disconnect_client`).
    pub fn client_session_host_ids(&self, client_tx: &Tx) -> Vec<String> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner
            .sessions
            .values()
            .filter(|s| s.client_tx.same_channel(client_tx))
            .map(|s| s.host_id.clone())
            .collect()
    }

    /// D34: запоминает (`Some`) или меняет владельца, список устройств которого
    /// показывает это соединение; `None` -- забыть соединение.
    pub fn watch_owner(&self, tx: &Tx, owner_id: Option<&str>) {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        inner.watchers.retain(|(t, _)| !t.same_channel(tx));
        if let Some(owner_id) = owner_id {
            inner.watchers.push((tx.clone(), owner_id.to_string()));
        }
    }

    /// D34: соединения, наблюдающие за владельцем `owner_id`.
    pub fn owner_watchers(&self, owner_id: &str) -> Vec<Tx> {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        inner
            .watchers
            .iter()
            .filter(|(_, o)| o == owner_id)
            .map(|(t, _)| t.clone())
            .collect()
    }

    /// Called when a client connection is dropped without an explicit `Bye`.
    /// Removes every session whose client tx is `client_tx` (normally at most
    /// one, see `JoinError::AlreadyInSession`), frees their hosts, and
    /// returns `(session_id, host_tx)` pairs for the caller to log (slice
    /// 3.5a: no `Bye` is sent for a signaling-only disconnect -- the P2P
    /// session is left running).
    pub fn disconnect_client(&self, client_tx: &Tx) -> Vec<(String, Tx)> {
        let mut inner = self.inner.lock().expect("registry mutex poisoned");
        let session_ids: Vec<String> = inner
            .sessions
            .iter()
            .filter(|(_, s)| s.client_tx.same_channel(client_tx))
            .map(|(id, _)| id.clone())
            .collect();
        let mut freed = Vec::with_capacity(session_ids.len());
        for session_id in session_ids {
            if let Some(session) = inner.sessions.remove(&session_id) {
                if let Some(host) = inner.hosts.get_mut(&session.host_id) {
                    host.session_id = None;
                }
                freed.push((session_id, session.host_tx));
            }
        }
        freed
    }
}

/// A random string of `len` characters drawn from `ID_CHARS`
/// (`a-z0-9`), used both for this module's own ids (`random_id`) and, via
/// `server::devices`, for device ids/secrets (slice 3.1) -- one generator so
/// the alphabet isn't duplicated.
pub fn random_token(len: usize) -> String {
    let mut rng = rand::rng();
    (0..len)
        .map(|_| ID_CHARS[rng.random_range(0..ID_CHARS.len())] as char)
        .collect()
}

pub fn random_id() -> String {
    random_token(ID_LEN)
}

fn random_pin() -> String {
    let mut rng = rand::rng();
    (0..PIN_LEN)
        .map(|_| char::from_digit(rng.random_range(0..10u32), 10).expect("0..10 is a valid digit"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    fn channel() -> (Tx, mpsc::Receiver<SignalMessage>) {
        let (tx, rx, _kill) = Tx::channel();
        (tx, rx)
    }

    fn msg() -> SignalMessage {
        SignalMessage::Error {
            message: "x".to_string(),
        }
    }

    fn ttl() -> Duration {
        Duration::from_secs(600)
    }

    #[test]
    fn wake_attempts_are_limited_per_device_and_expire() {
        let registry = Registry::new();
        let t0 = Instant::now();
        let cd = Duration::from_secs(10);
        assert!(registry.wake_attempt_allowed("d1", t0, cd));
        assert!(!registry.wake_attempt_allowed("d1", t0 + Duration::from_secs(9), cd));
        assert!(registry.wake_attempt_allowed("d2", t0 + Duration::from_secs(9), cd));
        assert!(registry.wake_attempt_allowed("d1", t0 + Duration::from_secs(10), cd));
    }

    #[test]
    fn router_online_threshold_and_first_poll_flag() {
        let registry = Registry::new();
        let t0 = Instant::now();
        assert!(!registry.router_online("r", t0));
        assert!(registry.router_last_poll_unix("r").is_none());
        assert!(registry.router_polled("r", t0), "first poll is a change");
        assert!(registry.router_last_poll_unix("r").is_some());
        assert!(registry.router_online("r", t0 + Duration::from_secs(29)));
        assert!(!registry.router_online("r", t0 + Duration::from_secs(30)));
        assert!(!registry.router_polled("r", t0 + Duration::from_secs(10)));
        assert!(!registry.router_polled("r", t0 + Duration::from_secs(25)));
        assert!(
            registry.router_polled("r", t0 + Duration::from_secs(60)),
            "stale poll means it was offline"
        );
    }

    #[test]
    fn router_queue_dedups_expires_drains_and_forgets() {
        let registry = Registry::new();
        let t0 = Instant::now();
        let m1 = "aa:bb:cc:dd:ee:01".to_string();
        let m2 = "aa:bb:cc:dd:ee:02".to_string();
        registry.enqueue_router_wake("r", &[m1.clone(), m1.clone()], t0);
        registry.enqueue_router_wake("r", &[m1.clone(), m2.clone()], t0 + Duration::from_secs(1));
        assert_eq!(
            registry.drain_router_wakes("r", t0 + Duration::from_secs(2)),
            vec![m1.clone(), m2.clone()]
        );
        assert!(registry
            .drain_router_wakes("r", t0 + Duration::from_secs(3))
            .is_empty());

        registry.enqueue_router_wake("r", std::slice::from_ref(&m1), t0);
        registry.enqueue_router_wake("r", std::slice::from_ref(&m2), t0 + Duration::from_secs(50));
        assert_eq!(
            registry.drain_router_wakes("r", t0 + Duration::from_secs(61)),
            vec![m2.clone()],
            "entry older than TTL is dropped"
        );

        registry.enqueue_router_wake("r", &[m1], t0);
        registry.router_polled("r", t0);
        registry.forget_router("r");
        assert!(registry.drain_router_wakes("r", t0).is_empty());
        assert!(!registry.router_online("r", t0));
    }

    #[test]
    fn host_tx_is_some_only_for_online_host() {
        let registry = Registry::new();
        let (tx, _rx) = channel();
        assert!(registry.host_tx("h").is_none());
        registry.register_host("h".to_string(), "H".to_string(), tx.clone(), None, false);
        assert!(registry.host_tx("h").expect("online").same_channel(&tx));
    }

    #[test]
    fn join_rotates_pin_for_host_that_opted_in() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (old_pin, _) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx.clone(),
            None,
            true,
        );
        let (client_tx, _rx) = channel();
        let (sid, host_id, _name, _tx, new_pin) = registry
            .join(&old_pin, client_tx, ttl(), Instant::now())
            .expect("join ok");
        let new_pin = new_pin.expect("rotated");
        assert_ne!(new_pin, old_pin);
        assert_eq!(host_id, "host1");

        let (client_tx_2, _rx2) = channel();
        assert_eq!(
            registry
                .join(&old_pin, client_tx_2, ttl(), Instant::now())
                .unwrap_err(),
            JoinError::UnknownPin
        );

        registry.close_session_by_host("host1", &sid);
        let (client_tx_3, _rx3) = channel();
        let (_, host_id, ..) = registry
            .join(&new_pin, client_tx_3, ttl(), Instant::now())
            .expect("new pin leads to the same host");
        assert_eq!(host_id, "host1");
    }

    #[test]
    fn join_without_rotation_flag_keeps_pin() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (pin, _) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );
        let (client_tx, _rx) = channel();
        let (sid, .., new_pin) = registry
            .join(&pin, client_tx, ttl(), Instant::now())
            .expect("join ok");
        assert!(new_pin.is_none());
        registry.close_session_by_host("host1", &sid);
        let (client_tx_2, _rx2) = channel();
        registry
            .join(&pin, client_tx_2, ttl(), Instant::now())
            .expect("same pin still works");
    }

    #[test]
    fn rotate_expired_pins_touches_only_expired_opted_in_hosts() {
        let registry = Registry::new();
        let (a_tx, _a_rx) = channel();
        let (b_tx, _b_rx) = channel();
        let (a_pin, _) =
            registry.register_host("a".to_string(), "a".to_string(), a_tx.clone(), None, true);
        let (b_pin, _) =
            registry.register_host("b".to_string(), "b".to_string(), b_tx, None, false);
        let now = Instant::now();

        assert!(registry.rotate_expired_pins(now, ttl()).is_empty());

        let rotated = registry.rotate_expired_pins(now + ttl(), ttl());
        assert_eq!(rotated.len(), 1);
        assert!(rotated[0].0.same_channel(&a_tx));
        assert_ne!(rotated[0].1, a_pin);

        let (c1, _r1) = channel();
        assert_eq!(
            registry.join(&a_pin, c1, ttl(), now).unwrap_err(),
            JoinError::UnknownPin
        );
        let (c2, _r2) = channel();
        registry
            .join(&b_pin, c2, ttl(), now)
            .expect("host without flag keeps its pin");
    }

    #[test]
    fn expired_pin_is_unknown_in_join_but_fresh_one_works() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (pin, _) =
            registry.register_host("host1".to_string(), "host".to_string(), host_tx, None, true);
        let (c1, _r1) = channel();
        assert_eq!(
            registry
                .join(&pin, c1, ttl(), Instant::now() + ttl())
                .unwrap_err(),
            JoinError::UnknownPin
        );
        let (c2, _r2) = channel();
        registry
            .join(&pin, c2, ttl(), Instant::now())
            .expect("fresh pin ok");
    }

    #[tokio::test]
    async fn tx_send_returns_full_and_kills_after_queue_overflow() {
        let (tx, _rx, _kill) = Tx::channel();
        for _ in 0..OUTBOUND_QUEUE {
            assert_eq!(tx.send(msg()), Ok(()));
        }
        assert_eq!(tx.send(msg()), Err(SendError::Full));
        assert!(timeout(Duration::from_millis(100), tx.killed())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn tx_killed_waits_until_kill_switch() {
        let (tx, _rx, kill) = Tx::channel();
        assert!(timeout(Duration::from_millis(50), tx.killed())
            .await
            .is_err());
        kill.kill();
        assert!(timeout(Duration::from_millis(50), tx.killed())
            .await
            .is_ok());
    }

    #[test]
    fn register_host_with_given_id_generates_six_digit_pin_and_no_displaced() {
        let registry = Registry::new();
        let (tx, _rx) = channel();
        let (pin, displaced) =
            registry.register_host("host1".to_string(), "host".to_string(), tx, None, false);

        assert_eq!(pin.len(), PIN_LEN);
        assert!(pin.chars().all(|c| c.is_ascii_digit()));
        assert!(displaced.is_none());
    }

    #[test]
    fn join_unknown_pin_fails() {
        let registry = Registry::new();
        let (client_tx, _rx) = channel();
        let err = registry
            .join(
                "000000",
                client_tx,
                Duration::from_secs(600),
                Instant::now(),
            )
            .unwrap_err();
        assert_eq!(err, JoinError::UnknownPin);
    }

    #[test]
    fn join_busy_host_fails() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (pin, _displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx_1, _rx1) = channel();
        registry
            .join(&pin, client_tx_1, Duration::from_secs(600), Instant::now())
            .expect("first join ok");

        let (client_tx_2, _rx2) = channel();
        let err = registry
            .join(&pin, client_tx_2, Duration::from_secs(600), Instant::now())
            .unwrap_err();
        assert_eq!(err, JoinError::HostBusy);
    }

    #[test]
    fn close_session_by_client_frees_host_for_same_pin() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (pin, _displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx, _rx) = channel();
        let (session_id, _host_id, _name, _host_tx, _new_pin) = registry
            .join(
                &pin,
                client_tx.clone(),
                Duration::from_secs(600),
                Instant::now(),
            )
            .expect("join ok");

        assert!(registry
            .close_session_by_client(&session_id, &client_tx)
            .is_some());

        let (client_tx_2, _rx2) = channel();
        let (_session_id_2, _host_id_2, _name, _host_tx, _new_pin) = registry
            .join(&pin, client_tx_2, Duration::from_secs(600), Instant::now())
            .expect("second join ok");

        // host is still registered and its pin/id unchanged
        assert!(registry.peer_tx_for_host("host1", "nonexistent").is_none());
    }

    #[test]
    fn re_registering_same_host_id_displaces_old_connection_and_invalidates_old_pin() {
        let registry = Registry::new();
        let (old_tx, _old_rx) = channel();
        let (old_pin, displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            old_tx.clone(),
            None,
            false,
        );
        assert!(displaced.is_none());

        let (new_tx, _new_rx) = channel();
        let (new_pin, displaced) =
            registry.register_host("host1".to_string(), "host".to_string(), new_tx, None, false);

        let displaced = displaced.expect("second registration displaces the first");
        assert!(displaced.host_tx.same_channel(&old_tx));
        assert!(displaced.session.is_none());

        let (client_tx, _rx) = channel();
        assert_eq!(
            registry
                .join(
                    &old_pin,
                    client_tx,
                    Duration::from_secs(600),
                    Instant::now()
                )
                .unwrap_err(),
            JoinError::UnknownPin
        );

        let (client_tx_2, _rx2) = channel();
        registry
            .join(
                &new_pin,
                client_tx_2,
                Duration::from_secs(600),
                Instant::now(),
            )
            .expect("new pin still works");
    }

    #[test]
    fn re_registering_host_in_session_displaces_and_returns_session_info() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (pin, _displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx, _client_rx) = channel();
        let (session_id, _host_id, _name, _host_tx, _new_pin) = registry
            .join(
                &pin,
                client_tx.clone(),
                Duration::from_secs(600),
                Instant::now(),
            )
            .expect("join ok");

        let (new_tx, _new_rx) = channel();
        let (_new_pin, displaced) =
            registry.register_host("host1".to_string(), "host".to_string(), new_tx, None, false);

        let displaced = displaced.expect("re-registration while in session displaces");
        let (displaced_session_id, displaced_client_tx) =
            displaced.session.expect("displaced host was in a session");
        assert_eq!(displaced_session_id, session_id);
        assert!(displaced_client_tx.same_channel(&client_tx));

        // the session is gone: the client can no longer be found via it
        assert!(registry
            .peer_tx_for_client(&session_id, &client_tx)
            .is_none());
    }

    #[test]
    fn is_current_host_is_false_for_displaced_tx() {
        let registry = Registry::new();
        let (old_tx, _old_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            old_tx.clone(),
            None,
            false,
        );
        assert!(registry.is_current_host("host1", &old_tx));
        assert!(!registry.is_current_host("other", &old_tx));

        let (new_tx, _new_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            new_tx.clone(),
            None,
            false,
        );
        assert!(!registry.is_current_host("host1", &old_tx));
        assert!(registry.is_current_host("host1", &new_tx));
    }

    #[test]
    fn unregister_host_with_stale_tx_is_a_no_op() {
        let registry = Registry::new();
        let (old_tx, _old_rx) = channel();
        let (_old_pin, _displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            old_tx.clone(),
            None,
            false,
        );

        let (new_tx, _new_rx) = channel();
        let (new_pin, _displaced) =
            registry.register_host("host1".to_string(), "host".to_string(), new_tx, None, false);

        // the stale (displaced) tx unregistering must not remove the new
        // registration
        assert!(registry.unregister_host("host1", &old_tx).is_none());

        let (client_tx, _rx) = channel();
        registry
            .join(
                &new_pin,
                client_tx,
                Duration::from_secs(600),
                Instant::now(),
            )
            .expect("new registration still works");
    }

    #[test]
    fn unregister_host_with_current_tx_removes_registration() {
        let registry = Registry::new();
        let (tx, _rx) = channel();
        let (pin, _displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            tx.clone(),
            None,
            false,
        );

        // No session was active, so a successful unregister also returns
        // `None` here -- verify success via the pin no longer working.
        assert!(registry.unregister_host("host1", &tx).is_none());

        let (client_tx, _rx2) = channel();
        assert_eq!(
            registry
                .join(&pin, client_tx, Duration::from_secs(600), Instant::now())
                .unwrap_err(),
            JoinError::UnknownPin
        );
    }

    #[test]
    fn join_by_host_id_for_unregistered_device_fails_with_host_offline() {
        let registry = Registry::new();
        let (client_tx, _rx) = channel();
        let err = registry
            .join_by_host_id("no-such-device", client_tx)
            .unwrap_err();
        assert_eq!(err, JoinError::HostOffline);
    }

    #[test]
    fn join_by_host_id_for_busy_device_fails_with_host_busy() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx_1, _rx1) = channel();
        registry
            .join_by_host_id("host1", client_tx_1)
            .expect("first join ok");

        let (client_tx_2, _rx2) = channel();
        let err = registry.join_by_host_id("host1", client_tx_2).unwrap_err();
        assert_eq!(err, JoinError::HostBusy);
    }

    #[test]
    fn join_by_host_id_success_is_visible_via_peer_tx_for_host() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx, _rx) = channel();
        let (session_id, host_name, _host_tx) = registry
            .join_by_host_id("host1", client_tx)
            .expect("join ok");

        assert_eq!(host_name, "host");
        assert!(registry.peer_tx_for_host("host1", &session_id).is_some());
    }

    #[test]
    fn join_by_pin_still_works_and_also_returns_the_hosts_id() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (pin, _displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx, _rx) = channel();
        let (_session_id, host_id, host_name, _host_tx, _new_pin) = registry
            .join(&pin, client_tx, Duration::from_secs(600), Instant::now())
            .expect("join ok");

        assert_eq!(host_id, "host1");
        assert_eq!(host_name, "host");
    }

    #[test]
    fn host_presence_reflects_disconnected_connected_and_busy_states() {
        let registry = Registry::new();
        assert_eq!(registry.host_presence("host1"), None);

        let (host_tx, _host_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );
        assert_eq!(registry.host_presence("host1"), Some(false));

        let (client_tx, _rx) = channel();
        registry
            .join_by_host_id("host1", client_tx)
            .expect("join ok");
        assert_eq!(registry.host_presence("host1"), Some(true));
    }

    /// Slice 3.2a/D35 (a): a host registering with a `session_id` the
    /// server doesn't know about (e.g. a P2P session that survived a
    /// signaling-only reconnect the server itself never saw) is "detached"
    /// -- the device is busy until the host's own `Bye` frees it, not until
    /// some client happens to end a session the server was never tracking.
    #[test]
    fn register_host_with_unknown_session_id_marks_it_busy_until_close_session_by_host() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        let (pin, displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            Some("s-live".to_string()),
            false,
        );
        assert!(displaced.is_none());
        assert_eq!(registry.host_presence("host1"), Some(true));

        let (client_tx, _rx) = channel();
        assert_eq!(
            registry
                .join(&pin, client_tx, Duration::from_secs(600), Instant::now())
                .unwrap_err(),
            JoinError::HostBusy
        );

        assert!(matches!(
            registry.close_session_by_host("host1", "s-live"),
            Some(None)
        ));
        assert_eq!(registry.host_presence("host1"), Some(false));

        let (client_tx_2, _rx2) = channel();
        registry
            .join(&pin, client_tx_2, Duration::from_secs(600), Instant::now())
            .expect("host is free again after close_session_by_host");
    }

    /// Slice 3.2a/D35 (b): a host re-registering with the *same*
    /// `session_id` it was last known to have (the ordinary case: its old
    /// signaling socket hadn't been noticed dead yet) re-attaches to the
    /// live session instead of losing it -- `Displaced.session` comes back
    /// `None`, the session's client tx is unchanged, and the client's own
    /// `Bye` still frees the host normally.
    #[test]
    fn re_registering_with_the_same_live_session_id_reattaches_without_losing_it() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx, _client_rx) = channel();
        let (session_id, _name, _host_tx) = registry
            .join_by_host_id("host1", client_tx.clone())
            .expect("join ok");

        let (new_tx, _new_rx) = channel();
        let (_new_pin, displaced) = registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            new_tx,
            Some(session_id.clone()),
            false,
        );

        let displaced = displaced.expect("re-registration displaces the old connection");
        assert!(
            displaced.session.is_none(),
            "a re-attached session must not be reported as lost"
        );
        assert_eq!(registry.host_presence("host1"), Some(true));

        let reattached_client_tx = registry
            .peer_tx_for_host("host1", &session_id)
            .expect("the session must still be reachable after re-attaching");
        assert!(reattached_client_tx.same_channel(&client_tx));

        assert!(registry
            .close_session_by_client(&session_id, &client_tx)
            .is_some());
        assert_eq!(registry.host_presence("host1"), Some(false));
    }

    /// Slice 3.2a/D35 (c): a host re-registering with `session_id: None`
    /// behaves exactly as before 3.2a -- the old connection's session (if
    /// any) is lost/displaced, not kept.
    #[test]
    fn re_registering_with_no_session_id_still_displaces_and_loses_the_session() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host".to_string(),
            host_tx,
            None,
            false,
        );

        let (client_tx, _client_rx) = channel();
        let (session_id, _name, _host_tx) = registry
            .join_by_host_id("host1", client_tx.clone())
            .expect("join ok");

        let (new_tx, _new_rx) = channel();
        let (_new_pin, displaced) =
            registry.register_host("host1".to_string(), "host".to_string(), new_tx, None, false);

        let displaced = displaced.expect("re-registration displaces the old connection");
        let (displaced_session_id, displaced_client_tx) = displaced
            .session
            .expect("the session must be reported as lost");
        assert_eq!(displaced_session_id, session_id);
        assert!(displaced_client_tx.same_channel(&client_tx));

        assert_eq!(registry.host_presence("host1"), Some(false));
    }

    /// Slice 3.2a/D35 (d): a `session_id` that belongs to a *different*
    /// host_id (contrived -- session ids are random, this shouldn't happen
    /// in practice, but the registry must not misattribute another host's
    /// live session) leaves that other host's session untouched, and marks
    /// the registering host "detached"/busy without a real session behind
    /// it.
    #[test]
    fn register_host_with_another_hosts_session_id_leaves_it_untouched_and_is_detached() {
        let registry = Registry::new();
        let (host1_tx, _host1_rx) = channel();
        registry.register_host(
            "host1".to_string(),
            "host one".to_string(),
            host1_tx,
            None,
            false,
        );
        let (client_tx, _client_rx) = channel();
        let (host1_session_id, _name, _host_tx) = registry
            .join_by_host_id("host1", client_tx.clone())
            .expect("join ok");

        let (host2_tx, _host2_rx) = channel();
        registry.register_host(
            "host2".to_string(),
            "host two".to_string(),
            host2_tx,
            Some(host1_session_id.clone()),
            false,
        );

        // host1's own session is untouched.
        assert_eq!(registry.host_presence("host1"), Some(true));
        assert!(registry
            .peer_tx_for_host("host1", &host1_session_id)
            .is_some());

        // host2 looks busy but has no real session behind it.
        assert_eq!(registry.host_presence("host2"), Some(true));
        assert!(registry
            .peer_tx_for_host("host2", &host1_session_id)
            .is_none());
    }

    #[test]
    fn join_by_host_id_refuses_a_client_already_in_session() {
        let registry = Registry::new();
        let (h1, _r1) = channel();
        let (h2, _r2) = channel();
        registry.register_host("host1".to_string(), "one".to_string(), h1, None, false);
        registry.register_host("host2".to_string(), "two".to_string(), h2, None, false);

        let (client_tx, _rx) = channel();
        registry
            .join_by_host_id("host1", client_tx.clone())
            .expect("first join ok");
        assert_eq!(
            registry.join_by_host_id("host2", client_tx).unwrap_err(),
            JoinError::AlreadyInSession
        );
        assert_eq!(registry.host_presence("host2"), Some(false));
    }

    #[test]
    fn disconnect_client_frees_every_session_of_that_client() {
        let registry = Registry::new();
        let (h1, _r1) = channel();
        registry.register_host("host1".to_string(), "one".to_string(), h1, None, false);
        let (client_tx, _rx) = channel();
        registry
            .join_by_host_id("host1", client_tx.clone())
            .expect("join ok");
        assert_eq!(registry.host_presence("host1"), Some(true));

        assert_eq!(registry.disconnect_client(&client_tx).len(), 1);
        assert_eq!(registry.host_presence("host1"), Some(false));
        assert!(registry.disconnect_client(&client_tx).is_empty());
    }

    #[test]
    fn watch_owner_registers_switches_and_forgets_a_connection() {
        let registry = Registry::new();
        let (a, _a_rx) = channel();
        let (b, _b_rx) = channel();
        registry.watch_owner(&a, Some("o1"));
        registry.watch_owner(&b, Some("o1"));
        assert_eq!(registry.owner_watchers("o1").len(), 2);

        registry.watch_owner(&a, Some("o2"));
        let o1 = registry.owner_watchers("o1");
        assert_eq!(o1.len(), 1);
        assert!(o1[0].same_channel(&b));
        let o2 = registry.owner_watchers("o2");
        assert_eq!(o2.len(), 1);
        assert!(o2[0].same_channel(&a));

        registry.watch_owner(&a, None);
        registry.watch_owner(&b, None);
        assert!(registry.owner_watchers("o1").is_empty());
        assert!(registry.owner_watchers("o2").is_empty());
    }

    #[test]
    fn session_host_ids_are_visible_before_closing() {
        let registry = Registry::new();
        let (host_tx, _host_rx) = channel();
        registry.register_host("A".to_string(), "a".to_string(), host_tx, None, false);
        let (client_tx, _client_rx) = channel();
        let (other_tx, _other_rx) = channel();
        let (sid, _name, _tx) = registry
            .join_by_host_id("A", client_tx.clone())
            .expect("join ok");
        assert_eq!(
            registry.session_host_id(&sid, &client_tx).as_deref(),
            Some("A")
        );
        assert!(registry.session_host_id(&sid, &other_tx).is_none());
        assert_eq!(registry.client_session_host_ids(&client_tx), vec!["A"]);
        assert!(registry.client_session_host_ids(&other_tx).is_empty());
    }

    #[test]
    fn register_host_with_foreign_session_id_does_not_remove_that_session() {
        let registry = Registry::new();
        let (a_tx, _a_rx) = channel();
        registry.register_host("A".to_string(), "a".to_string(), a_tx, None, false);
        let (client_tx, _client_rx) = channel();
        let (sid, _name, _host_tx) = registry.join_by_host_id("A", client_tx).expect("join ok");

        let (b_tx, _b_rx) = channel();
        registry.register_host(
            "B".to_string(),
            "b".to_string(),
            b_tx,
            Some(sid.clone()),
            false,
        );
        let (b_tx2, _b_rx2) = channel();
        let (_pin, displaced) =
            registry.register_host("B".to_string(), "b".to_string(), b_tx2, None, false);

        let displaced = displaced.expect("B is displaced");
        assert!(displaced.session.is_none());
        assert!(registry.peer_tx_for_host("A", &sid).is_some());
    }
}
