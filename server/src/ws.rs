//! `/ws` handler: the signaling protocol over one WebSocket connection.
//!
//! Every connection gets a read task (this module's `run_connection` and
//! friends, driven from the `on_upgrade` future) and an outgoing bounded queue
//! (`registry::Tx`, `OUTBOUND_QUEUE` messages) paired with a dedicated writer
//! task that serializes messages to the socket. Other connections push
//! messages to this one purely by holding a clone of its `Tx`. If the queue
//! overflows or the peer stops reading (`WRITE_TIMEOUT`), a kill switch closes
//! the connection: the read loop exits and runs its usual cleanup.

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use proto::control::HostOs;
use proto::signal::{
    BrowserEntry, DeviceEntry, DeviceKind, EmailCodePurpose, NetIface, Role, SignalMessage,
};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::time::{interval, timeout, timeout_at, MissedTickBehavior};

use crate::accounts::{self, EmailCodes};
use crate::ad::{self, AdError, SharedDirectory};
use crate::admin;
use crate::app::{AppState, Liveness};
use crate::db::{Db, SetEmailOutcome};
use crate::devices::{self, DeviceAuth};
use crate::ice::{self, IceConfig};
use crate::ip_limit::{GlobalLimiter, IpLimiter};
use crate::mail::SharedMailer;
use crate::owners;
use crate::passkeys::{
    self, DiscoverableAuthentication, PasskeyError, PasskeyRegistration, SharedWebauthn,
};
use crate::registry::{random_token, Registry, Tx};
use crate::wake;

/// Максимальный размер входящего WebSocket-сообщения/кадра. Самый большой
/// легитимный кадр: `Offer.sdp` — единицы КБ, JSON WebAuthn — 1–2 КБ. Дефолт
/// tungstenite (64 МиБ) давал OOM одним сообщением.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// Сколько ждём записи в сокет, прежде чем счесть пира не читающим.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Максимальная длина имени хоста и алиаса устройства, в символах.
pub const MAX_NAME_CHARS: usize = 64;

/// The client's IP: the first valid `X-Real-IP` value (the server sits behind
/// nginx, so the socket peer is the proxy), otherwise the socket peer.
/// S-4/M-3: `trust_proxy_headers == false` (LAN-хаб, прокси нет) -- заголовок
/// игнорируется, иначе любой клиент LAN подделал бы IP и обошёл ведро PIN.
pub fn client_ip(headers: &HeaderMap, peer: SocketAddr, trust_proxy_headers: bool) -> IpAddr {
    if !trust_proxy_headers {
        return peer.ip();
    }
    headers
        .get_all("x-real-ip")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| value.trim().parse::<IpAddr>().ok())
        .unwrap_or_else(|| peer.ip())
}

/// Что сервер знает о клиенте из апгрейда: IP и `User-Agent` (пустой, если
/// заголовка нет или он не UTF-8).
struct ClientInfo {
    ip: IpAddr,
    user_agent: String,
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let info = ClientInfo {
        ip: client_ip(&headers, peer, state.trust_proxy_headers),
        user_agent: headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string(),
    };
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state, info))
}

async fn handle_socket(socket: WebSocket, state: AppState, info: ClientInfo) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx, kill) = Tx::channel();

    let liveness = state.liveness;
    let mut writer = tokio::spawn(async move {
        let mut ping = interval(liveness.ping_interval);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The first tick fires immediately; the first Ping goes out one
        // interval from now.
        ping.tick().await;
        loop {
            let msg = tokio::select! {
                msg = rx.recv() => match msg {
                    Some(msg) => msg,
                    None => break,
                },
                _ = ping.tick() => {
                    match timeout(WRITE_TIMEOUT, sink.send(Message::Ping(Bytes::new()))).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => break,
                        Err(_) => {
                            tracing::warn!("peer not reading for 10s, closing connection");
                            kill.kill();
                            break;
                        }
                    }
                    continue;
                }
            };
            let json = match serde_json::to_string(&msg) {
                Ok(json) => json,
                Err(err) => {
                    tracing::error!(?err, "failed to serialize outgoing signal message");
                    continue;
                }
            };
            match timeout(WRITE_TIMEOUT, sink.send(Message::Text(json.into()))).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    tracing::warn!("peer not reading for 10s, closing connection");
                    kill.kill();
                    break;
                }
            }
        }
        let _ = timeout(WRITE_TIMEOUT, sink.close()).await;
    });

    tracing::info!("websocket connection opened");
    run_connection(
        &mut stream,
        tx.clone(),
        &state.registry,
        &state.ice,
        &state.db,
        &state.pin_limiter,
        &state.pin_global_limiter,
        &state.owner_limiter,
        &state.device_limiter,
        &state.webauthn,
        AccountDeps {
            mailer: &state.mailer,
            email_codes: &state.email_codes,
            email_code_limiter: &state.email_code_limiter,
            login_limiter: &state.login_limiter,
            lan_hub: state.lan_hub,
            admin_emails: &state.admin_emails,
            ad: state.directory.as_ref(),
            ad_confirm: state.ad_confirm,
        },
        info,
        liveness,
    )
    .await;
    tracing::info!("websocket connection closed");

    // Drop our own sender clone so the writer task's channel closes once no
    // other connection (via the registry) is still holding a clone either.
    drop(tx);
    // Даём дослать последний `Error`, но не ждём застрявшего пира.
    if timeout(Duration::from_secs(5), &mut writer).await.is_err() {
        writer.abort();
    }
}

/// Как долго `next_message` ждёт следующий кадр.
enum ReadLimit {
    /// Простой: любой кадр, включая Ping/Pong, сбрасывает таймер.
    Idle(Duration),
    /// Абсолютный срок (S-2): Ping/Pong его не продлевают, иначе соединение,
    /// так и не приславшее `Hello`/регистрацию, жило бы вечно.
    Deadline(Instant),
}

/// Максимум сообщений сигналинга в залпе на соединение (S-2).
/// 100/10 в секунду: залп ICE-кандидатов — десятки сообщений, `SessionStats`
/// идёт раз в 60 с, указатель мыши идёт по data channel, а не по сигналингу.
pub const MESSAGE_BURST: u32 = 100;
/// Пополнение бюджета сообщений, токенов в секунду.
pub const MESSAGE_REFILL_PER_SEC: f64 = 10.0;

/// Токен-бакет сообщений одного соединения: одно сообщение = 1 токен.
struct MessageBudget {
    burst: f64,
    refill_per_sec: f64,
    tokens: f64,
    updated: Instant,
}

impl MessageBudget {
    fn new(burst: u32, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            burst: f64::from(burst),
            refill_per_sec,
            tokens: f64::from(burst),
            updated: now,
        }
    }

    fn take_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.updated = now;
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Reads the next text frame and parses it as a `SignalMessage`. Returns
/// `None` when the connection is over (closed, transport error) or the frame
/// was invalid JSON / not text (an `Error` reply is sent for the latter).
/// Ping/Pong control frames are transparently skipped (axum answers Pings
/// automatically at the transport level) but they reset the read timeout:
/// if no frame of any kind arrives within `read_timeout`, the connection is
/// considered dead and `None` is returned (B3).
async fn next_message(
    stream: &mut SplitStream<WebSocket>,
    tx: &Tx,
    limit: ReadLimit,
) -> Option<SignalMessage> {
    loop {
        let read = async {
            match limit {
                ReadLimit::Idle(idle) => timeout(idle, stream.next()).await.map_err(|_| {
                    tracing::warn!("no frames for {idle:?}, closing connection");
                }),
                ReadLimit::Deadline(deadline) => timeout_at(deadline.into(), stream.next())
                    .await
                    .map_err(|_| {
                        tracing::warn!("handshake timeout, closing connection");
                    }),
            }
        };
        let item = tokio::select! {
            item = read => match item {
                Ok(item) => item,
                Err(()) => return None,
            },
            _ = tx.killed() => {
                tracing::info!(
                    "connection closed by server: outbound queue overflow or peer not reading"
                );
                return None;
            }
        };
        match item {
            Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                Ok(msg) => return Some(msg),
                Err(err) => {
                    tracing::debug!(?err, "invalid json from peer");
                    let _ = tx.send(SignalMessage::Error {
                        message: "invalid message".to_string(),
                    });
                    return None;
                }
            },
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(Message::Close(_))) | None => return None,
            Some(Ok(Message::Binary(_))) => {
                let _ = tx.send(SignalMessage::Error {
                    message: "invalid message".to_string(),
                });
                return None;
            }
            Some(Err(err)) => {
                tracing::warn!(?err, "websocket read error");
                return None;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_connection(
    stream: &mut SplitStream<WebSocket>,
    tx: Tx,
    registry: &Registry,
    ice: &IceConfig,
    db: &Db,
    pin_limiter: &IpLimiter,
    pin_global_limiter: &GlobalLimiter,
    owner_limiter: &IpLimiter,
    device_limiter: &IpLimiter,
    webauthn: &SharedWebauthn,
    account_deps: AccountDeps<'_>,
    info: ClientInfo,
    liveness: Liveness,
) {
    let pin_ttl = liveness.pin_ttl;
    let hello_deadline = Instant::now() + liveness.hello_timeout;
    let (role, version) = match next_message(stream, &tx, ReadLimit::Deadline(hello_deadline)).await
    {
        Some(SignalMessage::Hello { role, version }) => (role, version),
        Some(_) => {
            let _ = tx.send(SignalMessage::Error {
                message: "expected hello".to_string(),
            });
            return;
        }
        None => return,
    };

    match role {
        Role::Host => {
            run_host(
                stream,
                tx,
                registry,
                ice,
                db,
                device_limiter,
                account_deps.ad.is_some(),
                info.ip,
                version,
                liveness,
            )
            .await
        }
        Role::Client => {
            run_client(
                stream,
                tx,
                registry,
                ice,
                db,
                pin_limiter,
                pin_global_limiter,
                owner_limiter,
                webauthn,
                account_deps,
                info,
                liveness,
                pin_ttl,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_host(
    stream: &mut SplitStream<WebSocket>,
    tx: Tx,
    registry: &Registry,
    ice: &IceConfig,
    db: &Db,
    device_limiter: &IpLimiter,
    ad_mode: bool,
    ip: IpAddr,
    version: String,
    liveness: Liveness,
) {
    let read_timeout = liveness.read_timeout;
    let register_deadline = Instant::now() + liveness.auth_timeout;
    let (name, device, session_id, pin_rotation, ifaces, os) =
        match next_message(stream, &tx, ReadLimit::Deadline(register_deadline)).await {
            Some(SignalMessage::HostRegister {
                name,
                device,
                session_id,
                pin_rotation,
                ifaces,
                os,
            }) => (name, device, session_id, pin_rotation, ifaces, os),
            Some(_) => {
                let _ = tx.send(SignalMessage::Error {
                    message: "expected host_register".to_string(),
                });
                return;
            }
            None => return,
        };

    if device.is_none() && !device_limiter.check(ip) {
        tracing::warn!(%ip, "new device registration rate-limited");
        let _ = tx.send(SignalMessage::Error {
            message: "too many attempts".to_string(),
        });
        return;
    }

    let name = owners::truncate_chars(&name, MAX_NAME_CHARS).to_string();
    let auth = match devices::authenticate(db, device.as_ref(), &name, ice::now_unix() as i64) {
        Ok(auth) => auth,
        Err(err) => {
            tracing::error!(?err, "device authentication failed");
            let _ = tx.send(SignalMessage::Error {
                message: "internal error".to_string(),
            });
            return;
        }
    };

    let (host_id, issued_credentials) = match auth {
        DeviceAuth::Unknown => {
            let _ = tx.send(SignalMessage::Error {
                message: "unknown device".to_string(),
            });
            return;
        }
        DeviceAuth::BadSecret => {
            let _ = tx.send(SignalMessage::Error {
                message: "invalid device credentials".to_string(),
            });
            return;
        }
        DeviceAuth::Issued {
            device_id,
            credentials,
        } => {
            device_limiter.spend(ip);
            (device_id, Some(credentials))
        }
        DeviceAuth::Known { device_id } => (device_id, None),
    };

    if let Err(err) =
        db.set_host_version(&host_id, owners::truncate_chars(&version, MAX_NAME_CHARS))
    {
        tracing::error!(?err, "failed to record host version");
    }
    // D92: ОС хоста; `None` (старый хост) прежнее значение не стирает.
    if let Some(os) = os {
        if let Err(err) = db.set_host_os(&host_id, host_os_to_str(os)) {
            tracing::error!(?err, "failed to record host os");
        }
    }
    // Слайс W: пустой список (старый хост или не смог перечислить карты) не
    // стирает сохранённые; непустой -- валидируется и заменяет набор целиком.
    if !ifaces.is_empty() {
        let valid = wake::validate_ifaces(&ifaces);
        if let Err(err) = db.set_device_ifaces(&host_id, &valid) {
            tracing::error!(?err, "failed to record host network interfaces");
        }
    }

    let (pin, displaced) = registry.register_host(
        host_id.clone(),
        name,
        tx.clone(),
        session_id.clone(),
        pin_rotation,
    );
    tracing::info!(host_id = %host_id, "host registered");
    // Slice 3.2a (D35): the host reported a still-live session_id at
    // registration (survived a signaling-only reconnect, slice 3.5a).
    // `peer_tx_for_host` after the fact is the cheapest way to tell the two
    // cases apart for logging: `Some` means `register_host` found a
    // `SessionEntry` for it under this host_id and re-attached it; `None`
    // means it's "detached" -- unknown to the server, or belonging to a
    // different host_id -- so the device just looks busy until a `Bye`.
    if let Some(sid) = &session_id {
        match registry.peer_tx_for_host(&host_id, sid) {
            Some(_) => {
                tracing::info!(host_id = %host_id, session_id = %sid, "session re-attached after host reconnect");
            }
            None => {
                tracing::info!(host_id = %host_id, session_id = %sid, "host reports a live session unknown to the server");
            }
        }
    }
    if let Some(displaced) = displaced {
        tracing::info!(host_id = %host_id, "displaced an existing connection for this host_id");
        let _ = displaced.host_tx.send(SignalMessage::Error {
            message: "replaced by a new connection".to_string(),
        });
        if let Some((session_id, _client_tx)) = displaced.session {
            // The session is P2P; losing signaling (here, the host's old
            // socket being displaced) doesn't tear it down, so the client is
            // not told `Bye` -- it keeps talking to the host directly.
            tracing::info!(%session_id, "session left to p2p after signaling loss");
        }
    }
    // AD-режим (D94): список ПК общий -- устройство (новое или вернувшееся)
    // привязывается ко всем доменным владельцам; их онлайн-соединения узнают
    // о нём тем же `Devices`, что и о смене присутствия.
    if ad_mode {
        match db.link_device_to_ad_owners(&host_id, ice::now_unix() as i64) {
            Ok(0) => {}
            Ok(n) => tracing::info!(host_id = %host_id, linked = n, "device linked to ad owners"),
            Err(err) => tracing::error!(?err, "failed to link device to ad owners"),
        }
    }
    notify_device_owners(db, registry, &host_id);
    let _ = tx.send(SignalMessage::Registered {
        host_id: host_id.clone(),
        pin,
        ice_servers: ice.stun_servers(),
        device: issued_credentials,
    });

    let mut budget = MessageBudget::new(
        liveness.message_burst,
        liveness.message_refill_per_sec,
        Instant::now(),
    );
    loop {
        let msg = match next_message(stream, &tx, ReadLimit::Idle(read_timeout)).await {
            Some(msg) => msg,
            None => break,
        };
        if !budget.take_at(Instant::now()) {
            tracing::warn!(%ip, "message flood, closing connection");
            let _ = tx.send(SignalMessage::Error {
                message: "too many messages".to_string(),
            });
            break;
        }
        // S-8: вытесненное новым соединением хоста больше ничего не шлёт
        // в сеанс, который теперь принадлежит новому.
        if !registry.is_current_host(&host_id, &tx) {
            tracing::info!(host_id = %host_id, "displaced host connection closing");
            break;
        }

        match msg {
            SignalMessage::Offer {
                session_id,
                sdp,
                auth,
            } => match registry.peer_tx_for_host(&host_id, &session_id) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding offer host -> client");
                    let _ = peer.send(SignalMessage::Offer {
                        session_id,
                        sdp,
                        auth,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::Answer {
                session_id,
                sdp,
                auth,
            } => match registry.peer_tx_for_host(&host_id, &session_id) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding answer host -> client");
                    let _ = peer.send(SignalMessage::Answer {
                        session_id,
                        sdp,
                        auth,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::Ice {
                session_id,
                candidate,
            } => match registry.peer_tx_for_host(&host_id, &session_id) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding ice host -> client");
                    let _ = peer.send(SignalMessage::Ice {
                        session_id,
                        candidate,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            // Slice 3.2c: OPAQUE login messages the host sends toward the
            // client during `PeerJoined`-triggered authentication. Same
            // opaque-relay shape as `Offer`/`Ice` above -- the server never
            // interprets `payload`.
            SignalMessage::AuthRequired { session_id } => {
                match registry.peer_tx_for_host(&host_id, &session_id) {
                    Some(peer) => {
                        tracing::debug!(%session_id, "forwarding auth_required host -> client");
                        let _ = peer.send(SignalMessage::AuthRequired { session_id });
                    }
                    None => {
                        let _ = tx.send(SignalMessage::Error {
                            message: "not in session".to_string(),
                        });
                    }
                }
            }
            SignalMessage::PakeResponse {
                session_id,
                payload,
            } => match registry.peer_tx_for_host(&host_id, &session_id) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding pake_response host -> client");
                    let _ = peer.send(SignalMessage::PakeResponse {
                        session_id,
                        payload,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::AuthFailed {
                session_id,
                retry_after_secs,
            } => match registry.peer_tx_for_host(&host_id, &session_id) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding auth_failed host -> client");
                    let _ = peer.send(SignalMessage::AuthFailed {
                        session_id,
                        retry_after_secs,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::Bye { session_id, reason } => {
                match registry.close_session_by_host(&host_id, &session_id) {
                    Some(Some(client_tx)) => {
                        tracing::info!(%session_id, "host ended session");
                        end_session_logged(db, &session_id, "host_bye");
                        let _ = client_tx.send(SignalMessage::Bye { session_id, reason });
                        notify_device_owners(db, registry, &host_id);
                    }
                    Some(None) => {
                        // Slice 3.2a (D35): a "detached" session -- reported
                        // by the host at registration, never backed by a
                        // `SessionEntry` here (or one that belonged to a
                        // different host_id) -- there's no client to notify.
                        tracing::debug!(%session_id, "host ended a detached session, nothing to notify");
                        notify_device_owners(db, registry, &host_id);
                    }
                    None => {
                        // Unknown to the server -- most likely a stale
                        // `session_id` from before a signaling reconnect
                        // (slice 3.5a). The session is P2P and may well still
                        // be live; a quiet no-op instead of `Error`.
                        tracing::debug!(%session_id, "bye for a session not in session");
                    }
                }
            }
            // Журнал сеансов: кумулятивная статистика трафика от хоста. Ответа
            // нет; сеанса может не быть в registry (переподключение) -- решает
            // только БД, и хост трогает лишь свои строки.
            SignalMessage::SessionStats {
                session_id,
                bytes_sent,
                bytes_received,
                relay,
                final_report,
            } => {
                match db.record_session_stats(
                    &session_id,
                    &host_id,
                    bytes_sent,
                    bytes_received,
                    relay,
                    final_report,
                    ice::now_unix() as i64,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::debug!(%session_id, "session_stats for an unknown session");
                    }
                    Err(err) => tracing::error!(?err, "failed to record session stats"),
                }
            }
            _ => {
                let _ = tx.send(SignalMessage::Error {
                    message: "unexpected message".to_string(),
                });
                break;
            }
        }
    }

    tracing::info!(host_id = %host_id, "host disconnected");
    if let Some((session_id, _client_tx)) = registry.unregister_host(&host_id, &tx) {
        // Same reasoning as the displaced-connection case above: the socket
        // closing doesn't mean the P2P session is over, so no `Bye`.
        tracing::info!(%session_id, "session left to p2p after signaling loss");
    }
    notify_device_owners(db, registry, &host_id);
}

/// D92: `HostOs` -> строка serde для `devices.host_os`.
fn host_os_to_str(os: HostOs) -> &'static str {
    match os {
        HostOs::Macos => "macos",
        HostOs::Windows => "windows",
        HostOs::Linux => "linux",
        HostOs::Other => "other",
    }
}

/// D92: обратный разбор; неизвестная строка -> `None`.
fn host_os_from_str(s: &str) -> Option<HostOs> {
    match s {
        "macos" => Some(HostOs::Macos),
        "windows" => Some(HostOs::Windows),
        "linux" => Some(HostOs::Linux),
        "other" => Some(HostOs::Other),
        _ => None,
    }
}

/// VM-5: личный флаг «режим просмотра» пары (владелец, устройство) для
/// `PeerJoined`; ошибка БД -- `false` (сеанс не должен падать из-за флага).
fn pair_view_only(db: &Db, owner_id: &str, device_id: &str) -> bool {
    db.view_only(owner_id, device_id).unwrap_or_else(|err| {
        tracing::error!(?err, "failed to read view_only flag");
        false
    })
}

/// Builds the `DeviceEntry` list for `Authenticated`/`Devices`: the owner's
/// linked devices from the persistent store, each combined with its
/// sign-in-memory presence from the registry. One place for this so the
/// five branches below (`ClientAuth`, `ListDevices`, `ConnectDevice`'s
/// ownership check aside, `RenameDevice`, `ForgetDevice`) don't repeat it.
fn device_entries_for_owner(
    db: &Db,
    registry: &Registry,
    owner_id: &str,
) -> anyhow::Result<Vec<DeviceEntry>> {
    let devices = db.devices_for_owner(owner_id)?;
    let wake_rows = db.wake_devices_for_owner(owner_id)?;
    let mut ifaces = owner_ifaces(db, &devices)?;
    add_wake_device_ifaces(&mut ifaces, &wake_rows);
    let now = Instant::now();
    let mut entries: Vec<DeviceEntry> = devices
        .iter()
        .map(|device| {
            let presence = registry.host_presence(&device.device_id);
            DeviceEntry {
                device_id: device.device_id.clone(),
                name: device.name.clone(),
                alias: device.alias.clone(),
                online: presence.is_some(),
                busy: presence == Some(true),
                last_seen_at: device.last_seen_at,
                can_wake: presence.is_none()
                    && (!wakers_for(registry, &devices, &ifaces, &device.device_id).is_empty()
                        || !routers_for(registry, &wake_rows, &ifaces, &device.device_id, now)
                            .is_empty()),
                kind: DeviceKind::Host,
                os: device.host_os.as_deref().and_then(host_os_from_str),
                view_only: device.view_only,
            }
        })
        .collect();
    for row in &wake_rows {
        let manual = row.kind == "manual";
        let can_wake = manual
            && (!wakers_for(registry, &devices, &ifaces, &row.wake_id).is_empty()
                || !routers_for(registry, &wake_rows, &ifaces, &row.wake_id, now).is_empty());
        entries.push(DeviceEntry {
            device_id: row.wake_id.clone(),
            name: row.name.clone(),
            alias: None,
            online: !manual && registry.router_online(&row.wake_id, now),
            busy: false,
            last_seen_at: if manual {
                row.created_at
            } else {
                registry
                    .router_last_poll_unix(&row.wake_id)
                    .unwrap_or(row.created_at)
            },
            can_wake,
            kind: if manual {
                DeviceKind::Manual
            } else {
                DeviceKind::Router
            },
            os: None,
            view_only: false,
        });
    }
    Ok(entries)
}

/// D84: «ручные» устройства (kind manual) как цели будильника -- одна
/// условная карта `{ mac, network, prefix }` под ключом `wake_id`.
/// `select_wakers` берёт `ip & mask`, сетевой адрес подходит. Кандидатами-
/// будильниками остаются только онлайн-хосты (`devices_for_owner`).
fn add_wake_device_ifaces(
    ifaces: &mut HashMap<String, Vec<NetIface>>,
    rows: &[crate::db::WakeDeviceRow],
) {
    for row in rows {
        if let (true, Some(mac)) = (row.kind == "manual", row.mac.as_ref()) {
            ifaces.insert(
                row.wake_id.clone(),
                vec![NetIface {
                    mac: mac.clone(),
                    ipv4: row.network.clone(),
                    prefix: row.prefix,
                }],
            );
        }
    }
}

/// D84: сети по сохранённым картам хостов владельца (имя для показа --
/// alias, иначе name).
fn owner_wake_networks(db: &Db, owner_id: &str) -> anyhow::Result<Vec<proto::signal::WakeNetwork>> {
    let mut hosts = Vec::new();
    for device in db.devices_for_owner(owner_id)? {
        let shown = device.alias.clone().unwrap_or_else(|| device.name.clone());
        hosts.push((shown, db.device_ifaces(&device.device_id)?));
    }
    Ok(wake::owner_networks(&hosts))
}

/// Слайс W: сохранённые карты всех устройств владельца.
fn owner_ifaces(
    db: &Db,
    devices: &[crate::db::OwnedDevice],
) -> anyhow::Result<HashMap<String, Vec<NetIface>>> {
    let mut map = HashMap::new();
    for device in devices {
        map.insert(
            device.device_id.clone(),
            db.device_ifaces(&device.device_id)?,
        );
    }
    Ok(map)
}

/// Слайс W: будильники для `target_id` среди устройств владельца -- онлайн
/// (busy тоже годится) устройства с картами в той же подсети. Возвращает
/// (device_id будильника, что ему отправить).
fn wakers_for(
    registry: &Registry,
    devices: &[crate::db::OwnedDevice],
    ifaces: &HashMap<String, Vec<NetIface>>,
    target_id: &str,
) -> Vec<(String, Vec<proto::signal::WakeTarget>)> {
    let Some(target_ifaces) = ifaces.get(target_id).filter(|i| !i.is_empty()) else {
        return Vec::new();
    };
    let candidates: Vec<(String, Vec<NetIface>)> = devices
        .iter()
        .filter(|d| d.device_id != target_id)
        .filter(|d| registry.host_presence(&d.device_id).is_some())
        .filter_map(|d| {
            ifaces
                .get(&d.device_id)
                .map(|i| (d.device_id.clone(), i.clone()))
        })
        .collect();
    wake::select_wakers(target_ifaces, &candidates)
}

/// D85: онлайн-роутеры владельца, чья сеть совпадает с сетью карт цели.
/// Роутер подаётся кандидатом `select_wakers` с одной картой
/// `{mac: "", ipv4: network, prefix}`: `select_wakers` читает у кандидата только
/// адрес и префикс (mac кандидата не используется), а сетевой адрес сам
/// является валидным `ip & mask`. Возвращает (wake_id роутера, MAC целей).
fn routers_for(
    registry: &Registry,
    wake_rows: &[crate::db::WakeDeviceRow],
    ifaces: &HashMap<String, Vec<NetIface>>,
    target_id: &str,
    now: Instant,
) -> Vec<(String, Vec<String>)> {
    let Some(target_ifaces) = ifaces.get(target_id).filter(|i| !i.is_empty()) else {
        return Vec::new();
    };
    let candidates: Vec<(String, Vec<NetIface>)> = wake_rows
        .iter()
        .filter(|r| r.kind == "router" && registry.router_online(&r.wake_id, now))
        .map(|r| {
            (
                r.wake_id.clone(),
                vec![NetIface {
                    mac: String::new(),
                    ipv4: r.network.clone(),
                    prefix: r.prefix,
                }],
            )
        })
        .collect();
    wake::select_wakers(target_ifaces, &candidates)
        .into_iter()
        .map(|(id, targets)| (id, targets.into_iter().map(|t| t.mac).collect()))
        .collect()
}

/// U2: после входа по PIN отвязывает от владельца офлайн-дубли устройства
/// (то же имя и общий MAC) и переносит псевдоним. Ошибки БД только логируются.
fn displace_duplicates_logged(db: &Db, registry: &Registry, owner_id: &str, device_id: &str) {
    let candidates = match db.duplicate_candidates(owner_id, device_id) {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(?err, "failed to look up duplicate devices");
            return;
        }
    };
    let online: Vec<String> = candidates
        .into_iter()
        .filter(|id| registry.host_presence(id).is_some())
        .collect();
    match db.displace_duplicates(owner_id, device_id, &online) {
        Ok(gone) if !gone.is_empty() => {
            tracing::info!(count = gone.len(), ?gone, %device_id, "displaced offline duplicate devices");
        }
        Ok(_) => {}
        Err(err) => tracing::error!(?err, "failed to displace duplicate devices"),
    }
}

/// D34: присутствие или занятость устройства сменились -- каждому владельцу
/// устройства, у которого есть открытые клиентские соединения, шлём свежий
/// `Devices` (список собирается один раз на владельца). Ошибки БД только
/// логируются.
pub(crate) fn notify_device_owners(db: &Db, registry: &Registry, device_id: &str) {
    let owners = match db.owners_of_device(device_id) {
        Ok(owners) => owners,
        Err(err) => {
            tracing::warn!(?err, "failed to load device owners for presence push");
            return;
        }
    };
    for owner_id in owners {
        notify_owner(db, registry, &owner_id);
    }
}

/// Шлёт свежий `Devices` всем открытым клиентским соединениям владельца
/// (список собирается один раз). Ошибки БД только логируются.
pub(crate) fn notify_owner(db: &Db, registry: &Registry, owner_id: &str) {
    let watchers = registry.owner_watchers(owner_id);
    if watchers.is_empty() {
        return;
    }
    match device_entries_for_owner(db, registry, owner_id) {
        Ok(devices) => {
            for watcher in watchers {
                let _ = watcher.send(SignalMessage::Devices {
                    devices: devices.clone(),
                });
            }
        }
        Err(err) => tracing::warn!(?err, "failed to build devices for presence push"),
    }
}

/// Браузер, под которым авторизовано соединение (слайс 3.7a).
struct ClientSession {
    owner_id: String,
    token_id: String,
    /// Открытый токен соединения: нужен, чтобы вернуть его в `Authenticated`
    /// при привязке почты к текущему владельцу (на сервере хранится хеш).
    token: String,
}

/// Всё, что `run_client` нужно для учётных записей «почта + пароль»
/// (слайс 3.8a).
#[derive(Clone, Copy)]
struct AccountDeps<'a> {
    mailer: &'a SharedMailer,
    email_codes: &'a EmailCodes,
    email_code_limiter: &'a IpLimiter,
    login_limiter: &'a IpLimiter,
    /// Режим «LAN-хаб» (D47): шлётся клиенту в `Authenticated`.
    lan_hub: bool,
    /// Почты администраторов (A3), нижний регистр; в LAN-хабе пусто.
    admin_emails: &'a [String],
    /// Каталог AD (слайс AD, D94); `None` -- `AdLogin` отклоняется.
    ad: Option<&'a SharedDirectory>,
    /// AD-4: хост спрашивает пользователя ПК перед сеансом доменного
    /// владельца (`RCDESK_AD_CONFIRM`, только вместе с `ad`).
    ad_confirm: bool,
}

/// Режимы сервера, которые `Authenticated` сообщает клиенту.
#[derive(Clone, Copy)]
struct Flags {
    lan_hub: bool,
    ad_login: bool,
}

impl AccountDeps<'_> {
    fn flags(&self) -> Flags {
        Flags {
            lan_hub: self.lan_hub,
            ad_login: self.ad.is_some(),
        }
    }
}

/// Сообщения, выключенные в AD-режиме (D94): владельцем становятся только
/// входом доменной учёткой, привязка по PIN, passkey, почта с паролем и
/// ручные/роутерные устройства не нужны. Все пути ленивого создания владельца
/// (`ensure_owner`, `ensure_owner_quiet`) достижимы только из этих сообщений.
fn disabled_in_domain_mode(msg: &SignalMessage) -> bool {
    matches!(
        msg,
        SignalMessage::Join { .. }
            | SignalMessage::PasskeyRegisterStart
            | SignalMessage::PasskeyRegisterFinish { .. }
            | SignalMessage::PasskeyLoginStart
            | SignalMessage::PasskeyLoginFinish { .. }
            | SignalMessage::EmailCodeRequest { .. }
            | SignalMessage::EmailCodeConfirm { .. }
            | SignalMessage::PasswordLogin { .. }
            | SignalMessage::EmailChange { .. }
            | SignalMessage::AddManualDevice { .. }
            | SignalMessage::AddRouterWaker { .. }
    )
}

/// `ForgetDevice` в AD-режиме: общий список, поэтому устройство удаляется у
/// всех (само устройство и все привязки), и только если хост не в сети --
/// иначе он тут же вернулся бы. Всем онлайн-владельцам уходит `Devices`.
fn forget_device_for_all(db: &Db, registry: &Registry, owner_id: &str, device_id: &str, tx: &Tx) {
    let linked = match db.devices_for_owner(owner_id) {
        Ok(devices) => devices.iter().any(|d| d.device_id == device_id),
        Err(err) => {
            tracing::error!(?err, "failed to check device ownership");
            send_error(tx, "internal error");
            return;
        }
    };
    if !linked {
        send_error(tx, "device not linked");
        return;
    }
    if registry.host_presence(device_id).is_some() {
        send_error(tx, "device is online");
        return;
    }
    let owners = match db.owners_of_device(device_id) {
        Ok(owners) => owners,
        Err(err) => {
            tracing::error!(?err, "failed to load device owners");
            send_error(tx, "internal error");
            return;
        }
    };
    match db.delete_device(device_id) {
        Ok(true) => {
            tracing::info!(%device_id, owners = owners.len(), "device forgotten for all ad owners");
            for owner in owners {
                notify_owner(db, registry, &owner);
            }
        }
        Ok(false) => send_error(tx, "device not linked"),
        Err(err) => {
            tracing::error!(?err, "failed to delete device");
            send_error(tx, "internal error");
        }
    }
}

/// Сколько ждём отправки письма с кодом.
const MAIL_SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// Владелец соединения, если его токен ещё жив. Токен мог быть отозван
/// другим браузером — тогда соединение забывает владельца (`session = None`)
/// и ведёт себя как неавторизованное.
fn current_owner(db: &Db, session: &mut Option<ClientSession>) -> anyhow::Result<Option<String>> {
    let Some(current) = session else {
        return Ok(None);
    };
    if db.token_exists(&current.token_id)? {
        return Ok(Some(current.owner_id.clone()));
    }
    *session = None;
    Ok(None)
}

/// Закрывает запись журнала сеансов; ошибка БД только логируется.
pub(crate) fn end_session_logged(db: &Db, session_id: &str, reason: &str) {
    if let Err(err) = db.end_session(session_id, reason, ice::now_unix() as i64) {
        tracing::error!(?err, "failed to end session log row");
    }
}

/// Открывает запись журнала сеансов; ошибка БД только логируется.
fn insert_session_logged(
    db: &Db,
    session_id: &str,
    host_id: &str,
    owner_id: Option<&str>,
    via: &str,
    user_agent: &str,
) {
    let client_ua = owners::truncate_user_agent(user_agent);
    if let Err(err) = db.insert_session(
        session_id,
        host_id,
        owner_id,
        via,
        client_ua,
        ice::now_unix() as i64,
    ) {
        tracing::error!(?err, "failed to insert session log row");
        return;
    }
    // AD-режим (D94): кто именно подключился -- в лог (в журнале это
    // `sessions.actor`, снимок на этот момент).
    if let Some(owner_id) = owner_id {
        if let Ok(Some(actor)) = db.ad_actor(owner_id) {
            tracing::info!(%actor, device_id = %host_id, "ad session started");
        }
    }
}

/// `current_owner` для веток, которым владелец обязателен: сама отвечает
/// `not authenticated` / `internal error` и возвращает `None`.
fn require_owner(db: &Db, session: &mut Option<ClientSession>, tx: &Tx) -> Option<String> {
    match current_owner(db, session) {
        Ok(Some(owner_id)) => Some(owner_id),
        Ok(None) => {
            let _ = tx.send(SignalMessage::Error {
                message: "not authenticated".to_string(),
            });
            None
        }
        Err(err) => {
            tracing::error!(?err, "failed to check owner token");
            let _ = tx.send(SignalMessage::Error {
                message: "internal error".to_string(),
            });
            None
        }
    }
}

/// Что вернул `owner_for_read`.
enum ReadOwner {
    /// Владелец жив.
    Owner(String),
    /// Соединение анонимное (владельца не было или он вышел сам): запрос
    /// чтения отвечает пустым результатом.
    Anonymous,
    /// Ответ (`not authenticated` / `internal error`) уже отправлен.
    Handled,
}

/// Владелец для запросов чтения, которым аноним отвечает пусто. Если
/// владелец БЫЛ, но токен отозван посреди соединения (`owner_lost`),
/// отвечает `not authenticated`: по этой ошибке клиент узнаёт об отзыве.
fn owner_for_read(
    db: &Db,
    session: &mut Option<ClientSession>,
    owner_lost: &mut bool,
    tx: &Tx,
) -> ReadOwner {
    if session.is_none() && !*owner_lost {
        return ReadOwner::Anonymous;
    }
    match current_owner(db, session) {
        Ok(Some(owner_id)) => ReadOwner::Owner(owner_id),
        Ok(None) => {
            *owner_lost = true;
            send_error(tx, "not authenticated");
            ReadOwner::Handled
        }
        Err(err) => {
            tracing::error!(?err, "failed to check owner token");
            send_error(tx, "internal error");
            ReadOwner::Handled
        }
    }
}

/// Итог `ensure_owner_quiet`.
enum Ensured {
    /// У соединения уже был живой владелец.
    Existing(String),
    /// Владелец только что создан (`session` выставлен, клиент ещё не знает).
    Created(String),
    /// Исчерпан лимит создания владельцев с этого IP.
    Limited,
    /// Ошибка БД (залогирована).
    Failed,
}

/// Лениво заводит владельца соединения, если живого нет. Клиенту ничего не
/// шлёт: `Authenticated` отправляет `announce_owner`.
fn ensure_owner_quiet(
    db: &Db,
    owner_limiter: &IpLimiter,
    ip: IpAddr,
    user_agent: &str,
    session: &mut Option<ClientSession>,
) -> Ensured {
    match current_owner(db, session) {
        Ok(Some(owner_id)) => return Ensured::Existing(owner_id),
        Ok(None) => {}
        Err(err) => {
            tracing::error!(?err, "failed to check owner token");
            return Ensured::Failed;
        }
    }
    if !owner_limiter.check(ip) {
        tracing::warn!(%ip, "new owner creation rate-limited");
        return Ensured::Limited;
    }
    match owners::create_owner(db, user_agent, ice::now_unix() as i64) {
        Ok((owner_id, token_id, token)) => {
            owner_limiter.spend(ip);
            *session = Some(ClientSession {
                owner_id: owner_id.clone(),
                token_id,
                token,
            });
            Ensured::Created(owner_id)
        }
        Err(err) => {
            tracing::error!(?err, "failed to create owner");
            Ensured::Failed
        }
    }
}

/// Шлёт `Authenticated` с токеном и актуальным списком устройств владельца
/// соединения (если он есть).
fn announce_owner(
    db: &Db,
    registry: &Registry,
    session: &Option<ClientSession>,
    flags: Flags,
    tx: &Tx,
) {
    if let Some(current) = session {
        send_authenticated(
            db,
            registry,
            &current.owner_id,
            current.token.clone(),
            flags,
            tx,
        );
    }
}

/// Владелец для действий, которым он нужен: возвращает живого или лениво
/// заводит нового и сообщает клиенту токен (`Authenticated`). При лимите —
/// `too many attempts`, при ошибке БД — `internal error`, возвращает `None`.
#[allow(clippy::too_many_arguments)]
fn ensure_owner(
    db: &Db,
    registry: &Registry,
    owner_limiter: &IpLimiter,
    ip: IpAddr,
    user_agent: &str,
    flags: Flags,
    session: &mut Option<ClientSession>,
    tx: &Tx,
) -> Option<String> {
    match ensure_owner_quiet(db, owner_limiter, ip, user_agent, session) {
        Ensured::Existing(owner_id) => Some(owner_id),
        Ensured::Created(owner_id) => {
            announce_owner(db, registry, session, flags, tx);
            Some(owner_id)
        }
        Ensured::Limited => {
            send_error(tx, "too many attempts");
            None
        }
        Ensured::Failed => {
            send_error(tx, "internal error");
            None
        }
    }
}

/// Список браузеров владельца для `Browsers`; `current_token_id` помечает
/// токен этого соединения.
fn browser_entries(
    db: &Db,
    owner_id: &str,
    current_token_id: &str,
) -> anyhow::Result<Vec<BrowserEntry>> {
    Ok(db
        .tokens_for_owner(owner_id)?
        .into_iter()
        .map(|token| BrowserEntry {
            current: token.token_id == current_token_id,
            id: token.token_id,
            user_agent: token.user_agent,
            created_at: token.created_at,
            last_used_at: token.last_used_at,
        })
        .collect())
}

/// Выход: удаляет токен соединения, забывает владельца, шлёт `SignedOut`.
fn sign_out(db: &Db, session: &mut Option<ClientSession>, tx: &Tx) {
    if let Some(current) = session.take() {
        if let Err(err) = db.delete_token(&current.owner_id, &current.token_id) {
            tracing::error!(?err, "failed to delete token on sign out");
            let _ = tx.send(SignalMessage::Error {
                message: "internal error".to_string(),
            });
            return;
        }
    }
    let _ = tx.send(SignalMessage::SignedOut);
}

/// Ответ `Passkeys` со списком passkey владельца.
fn send_passkeys(db: &Db, owner_id: &str, tx: &Tx) {
    match passkeys::passkey_entries(db, owner_id) {
        Ok(passkeys) => {
            let _ = tx.send(SignalMessage::Passkeys { passkeys });
        }
        Err(err) => {
            tracing::error!(?err, "failed to load passkeys for owner");
            let _ = tx.send(SignalMessage::Error {
                message: "internal error".to_string(),
            });
        }
    }
}

/// S-7: сколько живёт начатая passkey-церемония до `Finish`.
const PASSKEY_CEREMONY_TTL: Duration = Duration::from_secs(5 * 60);

/// S-7: церемония свежа, пока с её старта прошло меньше `PASSKEY_CEREMONY_TTL`.
fn ceremony_fresh(started: Instant, now: Instant) -> bool {
    now.saturating_duration_since(started) < PASSKEY_CEREMONY_TTL
}

fn passkey_failed(tx: &Tx) {
    let _ = tx.send(SignalMessage::Error {
        message: "passkey failed".to_string(),
    });
}

/// Любая ошибка WebAuthn — `passkey failed` (причина только в логе),
/// ошибка БД — `internal error`.
fn passkey_error(tx: &Tx, err: PasskeyError) {
    match err {
        PasskeyError::Rejected(reason) => {
            tracing::warn!(%reason, "passkey ceremony rejected");
            passkey_failed(tx);
        }
        PasskeyError::Internal(err) => {
            tracing::error!(?err, "passkey ceremony failed");
            let _ = tx.send(SignalMessage::Error {
                message: "internal error".to_string(),
            });
        }
    }
}

/// Успешный вход по passkey: соединение становится владельцем аккаунта
/// `account_id`. Если до этого соединение было другим живым владельцем A:
/// анонимный A (без passkey) сливается в аккаунт — его привязки устройств
/// переезжают, сама запись A удаляется вместе с токенами; A-аккаунт (с
/// passkey) и A == B остаются как есть, у A удаляется только токен этого
/// соединения. Вход всегда выдаёт НОВЫЙ токен аккаунта; возвращает его.
fn switch_to_account(
    db: &Db,
    session: &mut Option<ClientSession>,
    account_id: &str,
    user_agent: &str,
    now: i64,
) -> anyhow::Result<String> {
    let previous = match current_owner(db, session)? {
        Some(previous_owner) => session.take().map(|s| (previous_owner, s.token_id)),
        None => None,
    };
    if let Some((previous_owner, previous_token)) = &previous {
        if !db.merge_anonymous_owner(previous_owner, account_id)? {
            db.delete_token(previous_owner, previous_token)?;
        }
    }
    let (token_id, token) = owners::issue_token(db, account_id, user_agent, now)?;
    *session = Some(ClientSession {
        owner_id: account_id.to_string(),
        token_id,
        token: token.clone(),
    });
    Ok(token)
}

fn send_error(tx: &Tx, message: &str) {
    let _ = tx.send(SignalMessage::Error {
        message: message.to_string(),
    });
}

/// AD-4: имя для окна подтверждения на ПК -- отображаемое имя доменного
/// владельца (как `ad_user` в `Authenticated`); `None` для не-AD владельца.
fn ad_consent_name(db: &Db, owner_id: &str) -> Option<String> {
    match db.ad_display_name(owner_id) {
        Ok(name) => name,
        Err(err) => {
            tracing::error!(?err, "failed to load ad display name for consent");
            None
        }
    }
}

/// `Authenticated` с устройствами владельца (ошибка загрузки устройств --
/// в лог и пустой список, как в соседних ветках).
fn send_authenticated(
    db: &Db,
    registry: &Registry,
    owner_id: &str,
    token: String,
    flags: Flags,
    tx: &Tx,
) {
    let devices = match device_entries_for_owner(db, registry, owner_id) {
        Ok(devices) => devices,
        Err(err) => {
            tracing::error!(?err, "failed to load devices for owner");
            Vec::new()
        }
    };
    let ad_user = match db.ad_display_name(owner_id) {
        Ok(name) => name,
        Err(err) => {
            tracing::error!(?err, "failed to load ad display name");
            None
        }
    };
    let _ = tx.send(SignalMessage::Authenticated {
        token: Some(token),
        devices,
        lan_hub: flags.lan_hub,
        ad_login: flags.ad_login,
        ad_user,
    });
}

/// Почта в списке администраторов (почты в `accounts` и в списке уже в
/// нижнем регистре).
fn is_admin_email(admin_emails: &[String], email: Option<&str>) -> bool {
    email.is_some_and(|email| admin_emails.iter().any(|admin| admin == email))
}

/// Администратор ли владелец. Ошибка БД -- в лог и `Error`, `None`.
fn require_admin(db: &Db, admin_emails: &[String], owner_id: &str, tx: &Tx) -> Option<()> {
    if admin_emails.is_empty() {
        send_error(tx, "forbidden");
        return None;
    }
    match db.email_for_owner(owner_id) {
        Ok(email) if is_admin_email(admin_emails, email.as_deref()) => Some(()),
        Ok(_) => {
            send_error(tx, "forbidden");
            None
        }
        Err(err) => {
            tracing::error!(?err, "failed to check admin");
            send_error(tx, "internal error");
            None
        }
    }
}

/// Снимок кабинета клиенту.
fn send_admin_data(db: &Db, registry: &Registry, tx: &Tx) {
    match admin::build_snapshot(db, registry, ice::now_unix() as i64) {
        Ok(data) => {
            let _ = tx.send(SignalMessage::AdminData { data });
        }
        Err(err) => {
            tracing::error!(?err, "failed to build admin snapshot");
            send_error(tx, "internal error");
        }
    }
}

/// `Account` с почтой владельца.
fn send_account(db: &Db, admin_emails: &[String], owner_id: &str, tx: &Tx) {
    match db.email_for_owner(owner_id) {
        Ok(email) => {
            let is_admin = is_admin_email(admin_emails, email.as_deref());
            let _ = tx.send(SignalMessage::Account { email, is_admin });
        }
        Err(err) => {
            tracing::error!(?err, "failed to load account for owner");
            send_error(tx, "internal error");
        }
    }
}

/// `EmailCodeRequest`: валидация, лимиты, выдача кода и отправка письма.
async fn handle_email_code_request(deps: AccountDeps<'_>, ip: IpAddr, email: &str, tx: &Tx) {
    let Some(email) = accounts::normalize_email(email) else {
        send_error(tx, "invalid email");
        return;
    };
    if !deps.email_code_limiter.check(ip) {
        tracing::warn!(%ip, "email code request rate-limited");
        send_error(tx, "too many attempts");
        return;
    }
    let Some(code) = deps.email_codes.issue(&email) else {
        tracing::warn!("email code refused: too frequent for this address");
        send_error(tx, "too many attempts");
        return;
    };
    deps.email_code_limiter.spend(ip);
    match timeout(MAIL_SEND_TIMEOUT, deps.mailer.send_code(&email, &code)).await {
        Ok(Ok(())) => {
            let _ = tx.send(SignalMessage::EmailCodeSent);
        }
        Ok(Err(err)) => {
            tracing::error!(?err, "failed to send email code");
            send_error(tx, "email unavailable");
        }
        Err(_) => {
            tracing::error!("sending email code timed out");
            send_error(tx, "email unavailable");
        }
    }
}

/// `EmailCodeConfirm`: регистрация (почта привязывается к текущему
/// владельцу) или сброс пароля (вход в существующий аккаунт).
#[allow(clippy::too_many_arguments)]
async fn handle_email_code_confirm(
    deps: AccountDeps<'_>,
    db: &Db,
    registry: &Registry,
    session: &mut Option<ClientSession>,
    owner_limiter: &IpLimiter,
    ip: IpAddr,
    user_agent: &str,
    tx: &Tx,
    email: &str,
    code: &str,
    password: String,
    purpose: Option<EmailCodePurpose>,
) {
    let Some(email) = accounts::normalize_email(email) else {
        send_error(tx, "invalid email");
        return;
    };
    if !accounts::password_is_valid(&password) {
        send_error(tx, "weak password");
        return;
    }
    if !deps.login_limiter.check(ip) {
        tracing::warn!(%ip, "email code confirm rate-limited");
        send_error(tx, "too many attempts");
        return;
    }
    if !deps.email_codes.verify(&email, code) {
        deps.login_limiter.spend(ip);
        send_error(tx, "wrong code");
        return;
    }
    let existing = match db.account_by_email(&email) {
        Ok(existing) => existing,
        Err(err) => {
            tracing::error!(?err, "failed to look up account");
            send_error(tx, "internal error");
            return;
        }
    };
    // Намерение клиента против фактического состояния: до argon2, ничего не меняем.
    match (purpose, existing.is_some()) {
        (Some(EmailCodePurpose::Reset), false) => {
            send_error(tx, "no such account");
            return;
        }
        (Some(EmailCodePurpose::Register), true) => {
            send_error(tx, "email taken");
            return;
        }
        _ => {}
    }
    // Владелец заводится до argon2 (лениво): без него регистрация невозможна.
    let register_owner = if existing.is_none() {
        match ensure_owner(
            db,
            registry,
            owner_limiter,
            ip,
            user_agent,
            deps.flags(),
            session,
            tx,
        ) {
            Some(owner_id) => Some(owner_id),
            None => return,
        }
    } else {
        None
    };
    let hash = match accounts::hash_password_blocking(password).await {
        Ok(hash) => hash,
        Err(err) => {
            tracing::error!(?err, "failed to hash password");
            send_error(tx, "internal error");
            return;
        }
    };
    let now = ice::now_unix() as i64;

    if let Some((account_id, _old_hash)) = existing {
        // Сброс пароля: новый хеш, все старые сессии аккаунта выкидываются.
        let result = db
            .set_password_hash(&account_id, &hash, now)
            .and_then(|_| db.delete_all_tokens(&account_id))
            .and_then(|_| switch_to_account(db, session, &account_id, user_agent, now));
        match result {
            Ok(token) => {
                send_authenticated(db, registry, &account_id, token, deps.flags(), tx);
                send_account(db, deps.admin_emails, &account_id, tx);
            }
            Err(err) => {
                tracing::error!(?err, "failed to reset password");
                send_error(tx, "internal error");
            }
        }
        return;
    }

    let Some(owner_id) = register_owner else {
        return;
    };
    match db.email_for_owner(&owner_id) {
        Ok(None) => {}
        Ok(Some(_)) => {
            send_error(tx, "already registered");
            return;
        }
        Err(err) => {
            tracing::error!(?err, "failed to check owner account");
            send_error(tx, "internal error");
            return;
        }
    }
    match db.insert_account(&owner_id, &email, &hash, now) {
        Ok(true) => {
            let token = session
                .as_ref()
                .map(|s| s.token.clone())
                .unwrap_or_default();
            send_authenticated(db, registry, &owner_id, token, deps.flags(), tx);
            send_account(db, deps.admin_emails, &owner_id, tx);
        }
        // Гонка: почту заняли между проверкой и вставкой.
        Ok(false) => send_error(tx, "already registered"),
        Err(err) => {
            tracing::error!(?err, "failed to insert account");
            send_error(tx, "internal error");
        }
    }
}

/// `PasswordLogin`: вход по почте и паролю с выравниванием времени ответа.
#[allow(clippy::too_many_arguments)]
async fn handle_password_login(
    deps: AccountDeps<'_>,
    db: &Db,
    registry: &Registry,
    session: &mut Option<ClientSession>,
    ip: IpAddr,
    user_agent: &str,
    tx: &Tx,
    email: &str,
    password: String,
) {
    if !deps.login_limiter.check(ip) {
        tracing::warn!(%ip, "password login rate-limited");
        send_error(tx, "too many attempts");
        return;
    }
    let account = match accounts::normalize_email(email) {
        Some(email) => match db.account_by_email(&email) {
            Ok(account) => account,
            Err(err) => {
                tracing::error!(?err, "failed to look up account");
                send_error(tx, "internal error");
                return;
            }
        },
        None => None,
    };
    let (account_id, hash) = match account {
        Some((account_id, hash)) => (Some(account_id), Some(hash)),
        None => (None, None),
    };
    // S-1: токен списывается ДО дорогого argon2, иначе N параллельных
    // соединений получат N хешей; успешная проверка токен возвращает.
    deps.login_limiter.spend(ip);
    let verified = match accounts::verify_password_blocking(hash, password).await {
        Ok(verified) => verified,
        Err(err) => {
            tracing::error!(?err, "failed to verify password");
            send_error(tx, "internal error");
            return;
        }
    };
    let Some(account_id) = account_id.filter(|_| verified) else {
        send_error(tx, "wrong email or password");
        return;
    };
    deps.login_limiter.refund(ip);
    let now = ice::now_unix() as i64;
    match switch_to_account(db, session, &account_id, user_agent, now) {
        Ok(token) => {
            send_authenticated(db, registry, &account_id, token, deps.flags(), tx);
            send_account(db, deps.admin_emails, &account_id, tx);
        }
        Err(err) => {
            tracing::error!(?err, "failed to sign in with password");
            send_error(tx, "internal error");
        }
    }
}

/// `AdLogin` (слайс AD, D94): вход доменной учёткой техподдержки. Проверку
/// делает каталог (LDAPS), сервер пароль не хранит. Токен лимита списывается
/// до проверки; успех и «каталог недоступен» его возвращают (это не перебор).
/// Каталог вызывается без мьютексов реестра и БД в руках.
#[allow(clippy::too_many_arguments)]
async fn handle_ad_login(
    deps: AccountDeps<'_>,
    db: &Db,
    registry: &Registry,
    session: &mut Option<ClientSession>,
    ip: IpAddr,
    user_agent: &str,
    tx: &Tx,
    login: &str,
    password: &str,
) {
    let Some(directory) = deps.ad else {
        send_error(tx, "domain login is disabled");
        return;
    };
    if !deps.login_limiter.check(ip) {
        tracing::warn!(%ip, "ad login rate-limited");
        send_error(tx, "too many attempts");
        return;
    }
    deps.login_limiter.spend(ip);
    let user = match ad::precheck(login, password) {
        Ok(login) => directory.authenticate(login, password).await,
        Err(err) => Err(err),
    };
    let user = match user {
        Ok(user) => user,
        Err(AdError::Rejected) => {
            tracing::warn!(%ip, "ad login rejected");
            send_error(tx, "wrong login or password, or no access");
            return;
        }
        Err(AdError::Unavailable) => {
            tracing::warn!(%ip, "ad login: domain controller unavailable");
            deps.login_limiter.refund(ip);
            send_error(tx, "domain controller unavailable");
            return;
        }
    };
    deps.login_limiter.refund(ip);
    let now = ice::now_unix() as i64;
    let new_owner_id = random_token(16);
    let result = db
        .ad_login_owner(
            &user.guid,
            &user.sam,
            user.display_name.as_deref(),
            &new_owner_id,
            now,
        )
        .and_then(|(owner_id, _created)| {
            // Список ПК общий: привязка ко всем хостам, которых ещё нет.
            db.link_all_devices_to_owner(&owner_id, now)?;
            let token = switch_to_account(db, session, &owner_id, user_agent, now)?;
            Ok((owner_id, token))
        });
    match result {
        Ok((owner_id, token)) => {
            tracing::info!(sam = %user.sam, "ad login accepted");
            send_authenticated(db, registry, &owner_id, token, deps.flags(), tx);
        }
        Err(err) => {
            tracing::error!(?err, "failed to sign in with ad");
            send_error(tx, "internal error");
        }
    }
}

/// `EmailChange`: смена почты аккаунта текущего владельца. Пароль
/// проверяется до кода, чтобы неверный пароль не сжигал код. Токены и
/// сессии не трогаются.
#[allow(clippy::too_many_arguments)]
async fn handle_email_change(
    deps: AccountDeps<'_>,
    db: &Db,
    session: &mut Option<ClientSession>,
    ip: IpAddr,
    tx: &Tx,
    email: &str,
    code: &str,
    password: String,
) {
    let Some(email) = accounts::normalize_email(email) else {
        send_error(tx, "invalid email");
        return;
    };
    if !deps.login_limiter.check(ip) {
        tracing::warn!(%ip, "email change rate-limited");
        send_error(tx, "too many attempts");
        return;
    }
    let Some(owner_id) = require_owner(db, session, tx) else {
        return;
    };
    let (old_email, hash) = match db.account_for_owner(&owner_id) {
        Ok(Some(account)) => account,
        Ok(None) => {
            send_error(tx, "no account");
            return;
        }
        Err(err) => {
            tracing::error!(?err, "failed to load account for owner");
            send_error(tx, "internal error");
            return;
        }
    };
    if email == old_email {
        send_error(tx, "same email");
        return;
    }
    // S-1: токен списывается ДО дорогого argon2; успешная проверка возвращает его.
    deps.login_limiter.spend(ip);
    match accounts::verify_password_blocking(Some(hash), password).await {
        Ok(true) => deps.login_limiter.refund(ip),
        Ok(false) => {
            send_error(tx, "wrong password");
            return;
        }
        Err(err) => {
            tracing::error!(?err, "failed to verify password");
            send_error(tx, "internal error");
            return;
        }
    }
    if !deps.email_codes.verify(&email, code) {
        deps.login_limiter.spend(ip);
        send_error(tx, "wrong code");
        return;
    }
    match db.set_account_email(&owner_id, &email) {
        Ok(SetEmailOutcome::Updated) => {}
        Ok(SetEmailOutcome::EmailTaken) => {
            send_error(tx, "email taken");
            return;
        }
        Ok(SetEmailOutcome::NoAccount) => {
            send_error(tx, "no account");
            return;
        }
        Err(err) => {
            tracing::error!(?err, "failed to change account email");
            send_error(tx, "internal error");
            return;
        }
    }
    send_account(db, deps.admin_emails, &owner_id, tx);
    // Уведомление на старый адрес: сбой не откатывает смену и клиенту не виден.
    match timeout(
        MAIL_SEND_TIMEOUT,
        deps.mailer.send_email_changed(&old_email, &email),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(?err, "failed to send email changed notice"),
        Err(_) => tracing::warn!("sending email changed notice timed out"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_client(
    stream: &mut SplitStream<WebSocket>,
    tx: Tx,
    registry: &Registry,
    ice: &IceConfig,
    db: &Db,
    pin_limiter: &IpLimiter,
    pin_global_limiter: &GlobalLimiter,
    owner_limiter: &IpLimiter,
    webauthn: &SharedWebauthn,
    account_deps: AccountDeps<'_>,
    info: ClientInfo,
    liveness: Liveness,
    pin_ttl: Duration,
) {
    let ClientInfo { ip, user_agent } = info;
    let read_timeout = liveness.read_timeout;
    let first_deadline = Instant::now() + liveness.auth_timeout;
    let mut first_message = true;
    let mut budget = MessageBudget::new(
        liveness.message_burst,
        liveness.message_refill_per_sec,
        Instant::now(),
    );
    // The owner this connection has authenticated as (slice 3.1), if any --
    // `ClientAuth` is optional, so an older client that never sends it stays
    // fully compatible, just without device linking/listing.
    let mut session: Option<ClientSession> = None;
    // Passkey ceremonies in flight on this connection (slice 3.7b): kept in
    // memory only, consumed by the matching `Finish`.
    // S-7: с владельцем и временем старта, чтобы Finish не жил вечно и не
    // переходил к другому владельцу.
    let mut passkey_registration: Option<(String, Instant, PasskeyRegistration)> = None;
    let mut passkey_login: Option<(Instant, DiscoverableAuthentication)> = None;
    // D34: владелец, за которым соединение сейчас числится в registry
    // (получатель push-`Devices`).
    let mut watched_owner: Option<String> = None;
    // Владелец БЫЛ, но его токен отозван посреди соединения: запросы чтения
    // отвечают `not authenticated`, а не пусто (как анониму). `known_owner` --
    // был ли владелец на прошлой итерации; штатные выходы (`SignOut`) его
    // сбрасывают, чтобы не считаться потерей.
    let mut owner_lost = false;
    let mut known_owner = false;

    loop {
        if session.is_some() {
            owner_lost = false;
        } else if known_owner {
            owner_lost = true;
        }
        known_owner = session.is_some();
        // Сверяем в начале каждой итерации, до `next_message`: ни один
        // `continue` ниже не пропустит смену владельца (вход, выход,
        // слияние, отзыв токена).
        let current_owner_id = session.as_ref().map(|s| s.owner_id.clone());
        if current_owner_id != watched_owner {
            registry.watch_owner(&tx, current_owner_id.as_deref());
            watched_owner = current_owner_id;
        }
        let limit = if first_message {
            ReadLimit::Deadline(first_deadline)
        } else {
            ReadLimit::Idle(read_timeout)
        };
        let msg = match next_message(stream, &tx, limit).await {
            Some(msg) => msg,
            None => break,
        };
        first_message = false;
        if !budget.take_at(Instant::now()) {
            tracing::warn!(%ip, "message flood, closing connection");
            let _ = tx.send(SignalMessage::Error {
                message: "too many messages".to_string(),
            });
            break;
        }
        if account_deps.ad.is_some() && disabled_in_domain_mode(&msg) {
            send_error(&tx, "disabled in domain mode");
            continue;
        }

        match msg {
            SignalMessage::ClientAuth { token } => {
                let now = ice::now_unix() as i64;
                match owners::lookup_token(db, token.as_deref(), &user_agent, now) {
                    Ok(Some((owner_id, token_id))) => {
                        session = Some(ClientSession {
                            owner_id,
                            token_id,
                            token: token.unwrap_or_default(),
                        });
                        announce_owner(db, registry, &session, account_deps.flags(), &tx);
                    }
                    Ok(None) => {
                        // Владелец заводится лениво (`ensure_owner`), не здесь.
                        session = None;
                        known_owner = false;
                        let _ = tx.send(SignalMessage::Authenticated {
                            token: None,
                            devices: Vec::new(),
                            lan_hub: account_deps.lan_hub,
                            ad_login: account_deps.ad.is_some(),
                            ad_user: None,
                        });
                    }
                    Err(err) => {
                        tracing::error!(?err, "owner authentication failed");
                        send_error(&tx, "internal error");
                    }
                }
            }
            SignalMessage::ListDevices => {
                let owner_id = match owner_for_read(db, &mut session, &mut owner_lost, &tx) {
                    ReadOwner::Owner(owner_id) => owner_id,
                    ReadOwner::Anonymous => {
                        let _ = tx.send(SignalMessage::Devices {
                            devices: Vec::new(),
                        });
                        continue;
                    }
                    ReadOwner::Handled => continue,
                };
                match device_entries_for_owner(db, registry, &owner_id) {
                    Ok(devices) => {
                        let _ = tx.send(SignalMessage::Devices { devices });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to load devices for owner");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                    }
                }
            }
            SignalMessage::ListBrowsers => {
                let owner_id = match owner_for_read(db, &mut session, &mut owner_lost, &tx) {
                    ReadOwner::Owner(owner_id) => owner_id,
                    ReadOwner::Anonymous => {
                        let _ = tx.send(SignalMessage::Browsers {
                            browsers: Vec::new(),
                        });
                        continue;
                    }
                    ReadOwner::Handled => continue,
                };
                let current = session.as_ref().map(|s| s.token_id.as_str()).unwrap_or("");
                match browser_entries(db, &owner_id, current) {
                    Ok(browsers) => {
                        let _ = tx.send(SignalMessage::Browsers { browsers });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to load browsers for owner");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                    }
                }
            }
            SignalMessage::RevokeBrowser { id } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };
                let current = session
                    .as_ref()
                    .map(|s| s.token_id.clone())
                    .unwrap_or_default();
                if id == current {
                    sign_out(db, &mut session, &tx);
                    known_owner = false;
                    continue;
                }
                match db
                    .delete_token(&owner_id, &id)
                    .and_then(|_| browser_entries(db, &owner_id, &current))
                {
                    Ok(browsers) => {
                        let _ = tx.send(SignalMessage::Browsers { browsers });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to revoke browser");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                    }
                }
            }
            SignalMessage::SignOut => {
                if require_owner(db, &mut session, &tx).is_none() {
                    continue;
                }
                sign_out(db, &mut session, &tx);
                known_owner = false;
            }
            SignalMessage::ListPasskeys => {
                let owner_id = match owner_for_read(db, &mut session, &mut owner_lost, &tx) {
                    ReadOwner::Owner(owner_id) => owner_id,
                    ReadOwner::Anonymous => {
                        let _ = tx.send(SignalMessage::Passkeys {
                            passkeys: Vec::new(),
                        });
                        continue;
                    }
                    ReadOwner::Handled => continue,
                };
                send_passkeys(db, &owner_id, &tx);
            }
            SignalMessage::PasskeyRegisterStart => {
                let Some(owner_id) = ensure_owner(
                    db,
                    registry,
                    owner_limiter,
                    ip,
                    &user_agent,
                    account_deps.flags(),
                    &mut session,
                    &tx,
                ) else {
                    continue;
                };
                // S-7: лимит числа ключей на владельца.
                match passkeys::ensure_passkey_capacity(db, &owner_id) {
                    Ok(()) => {}
                    Err(err) => {
                        passkey_error(&tx, err);
                        continue;
                    }
                }
                match passkeys::register_start(webauthn, db, &owner_id) {
                    Ok((options, state)) => {
                        passkey_registration = Some((owner_id.clone(), Instant::now(), state));
                        let _ = tx.send(SignalMessage::PasskeyRegisterOptions { options });
                    }
                    Err(err) => passkey_error(&tx, err),
                }
            }
            SignalMessage::PasskeyRegisterFinish { credential } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };
                let Some((started_owner, started, state)) = passkey_registration.take() else {
                    tracing::warn!("passkey register finish without start");
                    passkey_failed(&tx);
                    continue;
                };
                // S-7: чужой владелец или просроченная церемония.
                if started_owner != owner_id || !ceremony_fresh(started, Instant::now()) {
                    tracing::warn!("passkey register finish: owner mismatch or ceremony expired");
                    passkey_failed(&tx);
                    continue;
                }
                match passkeys::register_finish(
                    webauthn,
                    db,
                    &owner_id,
                    &state,
                    &credential,
                    &user_agent,
                    ice::now_unix() as i64,
                ) {
                    Ok(()) => send_passkeys(db, &owner_id, &tx),
                    Err(err) => passkey_error(&tx, err),
                }
            }
            SignalMessage::DeletePasskey { id } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };
                match db.delete_passkey(&owner_id, &id) {
                    Ok(_) => send_passkeys(db, &owner_id, &tx),
                    Err(err) => {
                        tracing::error!(?err, "failed to delete passkey");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                    }
                }
            }
            SignalMessage::PasskeyLoginStart => match passkeys::login_start(webauthn) {
                Ok((options, state)) => {
                    passkey_login = Some((Instant::now(), state));
                    let _ = tx.send(SignalMessage::PasskeyLoginOptions { options });
                }
                Err(err) => passkey_error(&tx, err),
            },
            SignalMessage::PasskeyLoginFinish { credential } => {
                let Some((started, state)) = passkey_login.take() else {
                    tracing::warn!("passkey login finish without start");
                    passkey_failed(&tx);
                    continue;
                };
                // S-7: просроченная церемония входа.
                if !ceremony_fresh(started, Instant::now()) {
                    tracing::warn!("passkey login finish: ceremony expired");
                    passkey_failed(&tx);
                    continue;
                }
                let now = ice::now_unix() as i64;
                let owner_id = match passkeys::login_finish(webauthn, db, state, &credential, now) {
                    Ok(owner_id) => owner_id,
                    Err(err) => {
                        passkey_error(&tx, err);
                        continue;
                    }
                };
                match switch_to_account(db, &mut session, &owner_id, &user_agent, now) {
                    Ok(token) => send_authenticated(
                        db,
                        registry,
                        &owner_id,
                        token,
                        account_deps.flags(),
                        &tx,
                    ),
                    Err(err) => {
                        tracing::error!(?err, "failed to sign in with passkey");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                    }
                }
            }
            SignalMessage::EmailCodeRequest { email } => {
                handle_email_code_request(account_deps, ip, &email, &tx).await;
            }
            SignalMessage::EmailCodeConfirm {
                email,
                code,
                password,
                purpose,
            } => {
                handle_email_code_confirm(
                    account_deps,
                    db,
                    registry,
                    &mut session,
                    owner_limiter,
                    ip,
                    &user_agent,
                    &tx,
                    &email,
                    &code,
                    password,
                    purpose,
                )
                .await;
            }
            SignalMessage::PasswordLogin { email, password } => {
                handle_password_login(
                    account_deps,
                    db,
                    registry,
                    &mut session,
                    ip,
                    &user_agent,
                    &tx,
                    &email,
                    password,
                )
                .await;
            }
            SignalMessage::AdLogin { login, password } => {
                handle_ad_login(
                    account_deps,
                    db,
                    registry,
                    &mut session,
                    ip,
                    &user_agent,
                    &tx,
                    &login,
                    &password,
                )
                .await;
                // Токен повторно входящего владельца мог быть отозван, а его
                // соединение снято с наблюдения (`ad_recheck`): подписываем
                // заново безусловно, даже если `owner_id` тот же.
                let owner_now = session.as_ref().map(|s| s.owner_id.clone());
                registry.watch_owner(&tx, owner_now.as_deref());
                watched_owner = owner_now;
            }
            SignalMessage::EmailChange {
                email,
                code,
                password,
            } => {
                handle_email_change(
                    account_deps,
                    db,
                    &mut session,
                    ip,
                    &tx,
                    &email,
                    &code,
                    password,
                )
                .await;
            }
            SignalMessage::AdminGet => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };
                if require_admin(db, account_deps.admin_emails, &owner_id, &tx).is_none() {
                    continue;
                }
                send_admin_data(db, registry, &tx);
            }
            SignalMessage::AdminSetNote {
                owner_id: target,
                note,
            } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };
                if require_admin(db, account_deps.admin_emails, &owner_id, &tx).is_none() {
                    continue;
                }
                let note = admin::normalize_note(note.as_deref());
                match db.set_admin_note(&target, note.as_deref()) {
                    Ok(_) => send_admin_data(db, registry, &tx),
                    Err(err) => {
                        tracing::error!(?err, "failed to set admin note");
                        send_error(&tx, "internal error");
                    }
                }
            }
            SignalMessage::GetAccount => {
                let owner_id = match owner_for_read(db, &mut session, &mut owner_lost, &tx) {
                    ReadOwner::Owner(owner_id) => owner_id,
                    ReadOwner::Anonymous => {
                        let _ = tx.send(SignalMessage::Account {
                            email: None,
                            is_admin: false,
                        });
                        continue;
                    }
                    ReadOwner::Handled => continue,
                };
                send_account(db, account_deps.admin_emails, &owner_id, &tx);
            }
            SignalMessage::ConnectDevice { device_id } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };

                let linked = match db.devices_for_owner(&owner_id) {
                    Ok(devices) => devices.iter().any(|d| d.device_id == device_id),
                    Err(err) => {
                        tracing::error!(?err, "failed to check device ownership");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                        continue;
                    }
                };
                if !linked {
                    let _ = tx.send(SignalMessage::Error {
                        message: "device not linked".to_string(),
                    });
                    continue;
                }

                match registry.join_by_host_id(&device_id, tx.clone()) {
                    Ok((session_id, host_name, host_tx)) => {
                        tracing::info!(%session_id, "client connected to device");
                        insert_session_logged(
                            db,
                            &session_id,
                            &device_id,
                            Some(&owner_id),
                            "device",
                            &user_agent,
                        );
                        // AD-4: окно подтверждения на ПК -- только если
                        // включено и владелец пришёл из AD.
                        let consent_from = if account_deps.ad_confirm {
                            ad_consent_name(db, &owner_id)
                        } else {
                            None
                        };
                        let _ = tx.send(SignalMessage::Joined {
                            session_id: session_id.clone(),
                            host_name,
                            ice_servers: ice.ice_servers(ice::now_unix(), &session_id),
                            awaiting_consent: consent_from.is_some(),
                            // `device_id` is the same id the client already
                            // used to ask for this connection (slice 3.5b):
                            // every registered host is a persistent device
                            // since 3.1, so this is always known here.
                            device_id: Some(device_id.clone()),
                        });
                        let _ = host_tx.send(SignalMessage::PeerJoined {
                            ice_servers: ice.ice_servers(ice::now_unix(), &session_id),
                            session_id,
                            view_only: pair_view_only(db, &owner_id, &device_id),
                            consent_from,
                        });
                        notify_device_owners(db, registry, &device_id);
                    }
                    Err(err) => {
                        let _ = tx.send(SignalMessage::Error {
                            message: err.message().to_string(),
                        });
                    }
                }
            }
            SignalMessage::WakeDevice { device_id } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };

                let devices = match db.devices_for_owner(&owner_id) {
                    Ok(devices) => devices,
                    Err(err) => {
                        tracing::error!(?err, "failed to check device ownership");
                        send_error(&tx, "internal error");
                        continue;
                    }
                };
                let wake_rows = match db.wake_devices_for_owner(&owner_id) {
                    Ok(rows) => rows,
                    Err(err) => {
                        tracing::error!(?err, "failed to load wake devices");
                        send_error(&tx, "internal error");
                        continue;
                    }
                };
                let wake_row = wake_rows.iter().find(|r| r.wake_id == device_id);
                if let Some(row) = wake_row {
                    if row.kind != "manual" {
                        send_error(&tx, "device not wakeable");
                        continue;
                    }
                } else {
                    if !devices.iter().any(|d| d.device_id == device_id) {
                        send_error(&tx, "device not linked");
                        continue;
                    }
                    if registry.host_presence(&device_id).is_some() {
                        send_error(&tx, "device online");
                        continue;
                    }
                }
                if !registry.wake_attempt_allowed(
                    &device_id,
                    Instant::now(),
                    Duration::from_secs(wake::WAKE_COOLDOWN_SECS),
                ) {
                    send_error(&tx, "too many attempts");
                    continue;
                }
                let mut ifaces = match owner_ifaces(db, &devices) {
                    Ok(ifaces) => ifaces,
                    Err(err) => {
                        tracing::error!(?err, "failed to load device interfaces");
                        send_error(&tx, "internal error");
                        continue;
                    }
                };
                add_wake_device_ifaces(&mut ifaces, &wake_rows);
                let mut sent = 0u32;
                for (waker_id, targets) in wakers_for(registry, &devices, &ifaces, &device_id) {
                    if let Some(waker_tx) = registry.host_tx(&waker_id) {
                        if waker_tx.send(SignalMessage::SendWake { targets }).is_ok() {
                            sent += 1;
                        }
                    }
                }
                let now = Instant::now();
                for (router_id, macs) in routers_for(registry, &wake_rows, &ifaces, &device_id, now)
                {
                    registry.enqueue_router_wake(&router_id, &macs, now);
                    sent += 1;
                }
                if sent == 0 {
                    send_error(&tx, "no waker online");
                    continue;
                }
                tracing::info!(%device_id, wakers = sent, "wake command sent");
                let _ = tx.send(SignalMessage::WakeSent {
                    device_id,
                    wakers: sent,
                });
            }
            SignalMessage::ListWakeNetworks => {
                let owner_id = match owner_for_read(db, &mut session, &mut owner_lost, &tx) {
                    ReadOwner::Owner(owner_id) => owner_id,
                    ReadOwner::Anonymous => {
                        let _ = tx.send(SignalMessage::WakeNetworks {
                            networks: Vec::new(),
                        });
                        continue;
                    }
                    ReadOwner::Handled => continue,
                };
                match owner_wake_networks(db, &owner_id) {
                    Ok(networks) => {
                        let _ = tx.send(SignalMessage::WakeNetworks { networks });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to load wake networks");
                        send_error(&tx, "internal error");
                    }
                }
            }
            SignalMessage::AddManualDevice {
                name,
                mac,
                network,
                prefix,
            } => {
                let Some(owner_id) = ensure_owner(
                    db,
                    registry,
                    owner_limiter,
                    ip,
                    &user_agent,
                    account_deps.flags(),
                    &mut session,
                    &tx,
                ) else {
                    continue;
                };

                let name = owners::truncate_chars(name.trim(), MAX_NAME_CHARS).to_string();
                if name.is_empty() {
                    send_error(&tx, "invalid name");
                    continue;
                }
                let Some(mac) = wake::normalize_mac(&mac) else {
                    send_error(&tx, "invalid mac");
                    continue;
                };
                let networks = match owner_wake_networks(db, &owner_id) {
                    Ok(networks) => networks,
                    Err(err) => {
                        tracing::error!(?err, "failed to load wake networks");
                        send_error(&tx, "internal error");
                        continue;
                    }
                };
                if !networks
                    .iter()
                    .any(|n| n.network == network && n.prefix == prefix)
                {
                    send_error(&tx, "unknown network");
                    continue;
                }
                let rows = match db.wake_devices_for_owner(&owner_id) {
                    Ok(rows) => rows,
                    Err(err) => {
                        tracing::error!(?err, "failed to load wake devices");
                        send_error(&tx, "internal error");
                        continue;
                    }
                };
                if rows
                    .iter()
                    .any(|r| r.kind == "manual" && r.mac.as_deref() == Some(mac.as_str()))
                {
                    send_error(&tx, "duplicate mac");
                    continue;
                }
                if rows.len() >= wake::MAX_WAKE_DEVICES {
                    send_error(&tx, "too many devices");
                    continue;
                }
                if let Err(err) = db.insert_wake_device(
                    &random_token(16),
                    &owner_id,
                    "manual",
                    &name,
                    Some(&mac),
                    &network,
                    prefix,
                    ice::now_unix() as i64,
                ) {
                    tracing::error!(?err, "failed to insert manual device");
                    send_error(&tx, "internal error");
                    continue;
                }
                match device_entries_for_owner(db, registry, &owner_id) {
                    Ok(devices) => {
                        let _ = tx.send(SignalMessage::Devices { devices });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to load devices for owner");
                        send_error(&tx, "internal error");
                    }
                }
            }
            SignalMessage::AddRouterWaker {
                name,
                network,
                prefix,
            } => {
                let Some(owner_id) = ensure_owner(
                    db,
                    registry,
                    owner_limiter,
                    ip,
                    &user_agent,
                    account_deps.flags(),
                    &mut session,
                    &tx,
                ) else {
                    continue;
                };

                let name = owners::truncate_chars(name.trim(), MAX_NAME_CHARS).to_string();
                if name.is_empty() {
                    send_error(&tx, "invalid name");
                    continue;
                }
                let networks = match owner_wake_networks(db, &owner_id) {
                    Ok(networks) => networks,
                    Err(err) => {
                        tracing::error!(?err, "failed to load wake networks");
                        send_error(&tx, "internal error");
                        continue;
                    }
                };
                if !networks
                    .iter()
                    .any(|n| n.network == network && n.prefix == prefix)
                {
                    send_error(&tx, "unknown network");
                    continue;
                }
                let count = match db.wake_devices_for_owner(&owner_id) {
                    Ok(rows) => rows.len(),
                    Err(err) => {
                        tracing::error!(?err, "failed to load wake devices");
                        send_error(&tx, "internal error");
                        continue;
                    }
                };
                if count >= wake::MAX_WAKE_DEVICES {
                    send_error(&tx, "too many devices");
                    continue;
                }
                let device_id = random_token(16);
                let token = crate::devices::random_secret();
                if let Err(err) = db.insert_router_waker(
                    &device_id,
                    &owner_id,
                    &name,
                    &network,
                    prefix,
                    &crate::devices::hash_secret(&token),
                    ice::now_unix() as i64,
                ) {
                    tracing::error!(?err, "failed to insert router waker");
                    send_error(&tx, "internal error");
                    continue;
                }
                let _ = tx.send(SignalMessage::RouterWakerAdded { device_id, token });
                match device_entries_for_owner(db, registry, &owner_id) {
                    Ok(devices) => {
                        let _ = tx.send(SignalMessage::Devices { devices });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to load devices for owner");
                        send_error(&tx, "internal error");
                    }
                }
            }
            SignalMessage::RenameDevice { device_id, alias } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };

                match db.wake_devices_for_owner(&owner_id) {
                    Ok(rows) if rows.iter().any(|r| r.wake_id == device_id) => {
                        let name = alias
                            .as_deref()
                            .map(|a| owners::truncate_chars(a.trim(), MAX_NAME_CHARS))
                            .filter(|a| !a.is_empty());
                        if let Some(name) = name {
                            if let Err(err) = db.rename_wake_device(&owner_id, &device_id, name) {
                                tracing::error!(?err, "failed to rename wake device");
                                send_error(&tx, "internal error");
                                continue;
                            }
                        }
                        match device_entries_for_owner(db, registry, &owner_id) {
                            Ok(devices) => {
                                let _ = tx.send(SignalMessage::Devices { devices });
                            }
                            Err(err) => {
                                tracing::error!(?err, "failed to load devices for owner");
                                send_error(&tx, "internal error");
                            }
                        }
                        continue;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::error!(?err, "failed to load wake devices");
                        send_error(&tx, "internal error");
                        continue;
                    }
                }

                let alias = alias
                    .as_deref()
                    .map(|a| owners::truncate_chars(a, MAX_NAME_CHARS));
                match db.set_alias(&owner_id, &device_id, alias) {
                    Ok(true) => match device_entries_for_owner(db, registry, &owner_id) {
                        Ok(devices) => {
                            let _ = tx.send(SignalMessage::Devices { devices });
                        }
                        Err(err) => {
                            tracing::error!(?err, "failed to load devices for owner");
                            let _ = tx.send(SignalMessage::Error {
                                message: "internal error".to_string(),
                            });
                        }
                    },
                    Ok(false) => {
                        let _ = tx.send(SignalMessage::Error {
                            message: "device not linked".to_string(),
                        });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to set device alias");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                    }
                }
            }
            SignalMessage::SetDeviceViewOnly { device_id, on } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };

                match db.set_view_only(&owner_id, &device_id, on) {
                    Ok(true) => match device_entries_for_owner(db, registry, &owner_id) {
                        Ok(devices) => {
                            let _ = tx.send(SignalMessage::Devices { devices });
                        }
                        Err(err) => {
                            tracing::error!(?err, "failed to load devices for owner");
                            send_error(&tx, "internal error");
                        }
                    },
                    Ok(false) => send_error(&tx, "device not linked"),
                    Err(err) => {
                        tracing::error!(?err, "failed to set device view_only");
                        send_error(&tx, "internal error");
                    }
                }
            }
            SignalMessage::ForgetDevice { device_id } => {
                let Some(owner_id) = require_owner(db, &mut session, &tx) else {
                    continue;
                };
                if account_deps.ad.is_some() {
                    forget_device_for_all(db, registry, &owner_id, &device_id, &tx);
                    continue;
                }

                match db.delete_wake_device(&owner_id, &device_id) {
                    Ok(true) => {
                        registry.forget_router(&device_id);
                        match device_entries_for_owner(db, registry, &owner_id) {
                            Ok(devices) => {
                                let _ = tx.send(SignalMessage::Devices { devices });
                            }
                            Err(err) => {
                                tracing::error!(?err, "failed to load devices for owner");
                                send_error(&tx, "internal error");
                            }
                        }
                        continue;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::error!(?err, "failed to delete wake device");
                        send_error(&tx, "internal error");
                        continue;
                    }
                }

                match db.unlink_device(&owner_id, &device_id) {
                    Ok(true) => match device_entries_for_owner(db, registry, &owner_id) {
                        Ok(devices) => {
                            let _ = tx.send(SignalMessage::Devices { devices });
                        }
                        Err(err) => {
                            tracing::error!(?err, "failed to load devices for owner");
                            let _ = tx.send(SignalMessage::Error {
                                message: "internal error".to_string(),
                            });
                        }
                    },
                    Ok(false) => {
                        let _ = tx.send(SignalMessage::Error {
                            message: "device not linked".to_string(),
                        });
                    }
                    Err(err) => {
                        tracing::error!(?err, "failed to unlink device");
                        let _ = tx.send(SignalMessage::Error {
                            message: "internal error".to_string(),
                        });
                    }
                }
            }
            SignalMessage::Join { pin } => {
                if !pin_limiter.check(ip) {
                    tracing::warn!(%ip, "pin attempts rate-limited");
                    let _ = tx.send(SignalMessage::Error {
                        message: "too many attempts".to_string(),
                    });
                    continue;
                }
                if !pin_global_limiter.check() {
                    tracing::warn!(%ip, "pin attempts rate-limited globally");
                    let _ = tx.send(SignalMessage::Error {
                        message: "too many attempts".to_string(),
                    });
                    continue;
                }
                match registry.join(&pin, tx.clone(), pin_ttl, Instant::now()) {
                    Ok((session_id, host_id, host_name, host_tx, new_pin)) => {
                        tracing::info!(%session_id, "client joined");
                        // Владелец нужен для привязки устройства и журнала
                        // сеансов: заводится лениво. Лимит/ошибка БД -- сеанс
                        // идёт без владельца.
                        let (owner, created) = match ensure_owner_quiet(
                            db,
                            owner_limiter,
                            ip,
                            &user_agent,
                            &mut session,
                        ) {
                            Ensured::Existing(owner_id) => (Some(owner_id), false),
                            Ensured::Created(owner_id) => (Some(owner_id), true),
                            Ensured::Limited | Ensured::Failed => (None, false),
                        };
                        insert_session_logged(
                            db,
                            &session_id,
                            &host_id,
                            owner.as_deref(),
                            "pin",
                            &user_agent,
                        );
                        let _ = tx.send(SignalMessage::Joined {
                            session_id: session_id.clone(),
                            host_name,
                            ice_servers: ice.ice_servers(ice::now_unix(), &session_id),
                            // `host_id` is the device's persistent id (slice
                            // 3.1: every registered host is one) -- carried
                            // back so the client can reconnect to the same
                            // device later without a PIN (slice 3.5b).
                            device_id: Some(host_id.clone()),
                            awaiting_consent: false,
                        });
                        // VM-5: флаг пары только если связь уже была до этого
                        // входа (`link_device` ниже): новая привязка и
                        // анонимный PIN -- `false`.
                        let view_only = owner
                            .as_deref()
                            .is_some_and(|owner_id| pair_view_only(db, owner_id, &host_id));
                        let _ = host_tx.send(SignalMessage::PeerJoined {
                            ice_servers: ice.ice_servers(ice::now_unix(), &session_id),
                            session_id,
                            view_only,
                            consent_from: None,
                        });
                        if let Some(pin) = new_pin {
                            let _ = host_tx.send(SignalMessage::PinChanged { pin });
                        }
                        if let Some(owner_id) = owner {
                            if let Err(err) =
                                db.link_device(&owner_id, &host_id, ice::now_unix() as i64)
                            {
                                tracing::error!(?err, "failed to link device to owner");
                            }
                            displace_duplicates_logged(db, registry, &owner_id, &host_id);
                        }
                        // Клиент узнаёт токен нового владельца и список уже с
                        // этим хостом.
                        if created {
                            announce_owner(db, registry, &session, account_deps.flags(), &tx);
                        }
                        notify_device_owners(db, registry, &host_id);
                    }
                    Err(err) => {
                        // Any failed join is an attempt: `host busy` or
                        // `already in session` would otherwise confirm for
                        // free that the PIN is correct.
                        pin_limiter.spend(ip);
                        pin_global_limiter.spend();
                        tracing::info!(%ip, error = err.message(), "join rejected");
                        let _ = tx.send(SignalMessage::Error {
                            message: err.message().to_string(),
                        });
                    }
                }
            }
            SignalMessage::Offer {
                session_id,
                sdp,
                auth,
            } => match registry.peer_tx_for_client(&session_id, &tx) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding offer client -> host");
                    let _ = peer.send(SignalMessage::Offer {
                        session_id,
                        sdp,
                        auth,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::Answer {
                session_id,
                sdp,
                auth,
            } => match registry.peer_tx_for_client(&session_id, &tx) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding answer client -> host");
                    let _ = peer.send(SignalMessage::Answer {
                        session_id,
                        sdp,
                        auth,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::Ice {
                session_id,
                candidate,
            } => match registry.peer_tx_for_client(&session_id, &tx) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding ice client -> host");
                    let _ = peer.send(SignalMessage::Ice {
                        session_id,
                        candidate,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            // Slice 3.2c: OPAQUE login messages the client sends toward the
            // host in response to `AuthRequired`. Same opaque-relay shape as
            // `Offer`/`Ice` above -- the server never interprets `payload`.
            SignalMessage::PakeStart {
                session_id,
                payload,
            } => match registry.peer_tx_for_client(&session_id, &tx) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding pake_start client -> host");
                    let _ = peer.send(SignalMessage::PakeStart {
                        session_id,
                        payload,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::PakeFinish {
                session_id,
                payload,
            } => match registry.peer_tx_for_client(&session_id, &tx) {
                Some(peer) => {
                    tracing::debug!(%session_id, "forwarding pake_finish client -> host");
                    let _ = peer.send(SignalMessage::PakeFinish {
                        session_id,
                        payload,
                    });
                }
                None => {
                    let _ = tx.send(SignalMessage::Error {
                        message: "not in session".to_string(),
                    });
                }
            },
            SignalMessage::Bye { session_id, reason } => {
                let session_host = registry.session_host_id(&session_id, &tx);
                match registry.close_session_by_client(&session_id, &tx) {
                    Some(host_tx) => {
                        tracing::info!(%session_id, "client ended session");
                        end_session_logged(db, &session_id, "client_bye");
                        let _ = host_tx.send(SignalMessage::Bye { session_id, reason });
                        if let Some(host_id) = session_host {
                            notify_device_owners(db, registry, &host_id);
                        }
                    }
                    None => {
                        // Unknown to the server -- most likely a stale
                        // `session_id` from before a signaling reconnect
                        // (slice 3.5a). The session is P2P and may well still
                        // be live; a quiet no-op instead of `Error`.
                        tracing::debug!(%session_id, "bye for a session not in session");
                    }
                }
            }
            _ => {
                let _ = tx.send(SignalMessage::Error {
                    message: "unexpected message".to_string(),
                });
                break;
            }
        }
    }

    let freed_hosts = registry.client_session_host_ids(&tx);
    for (session_id, _host_tx) in registry.disconnect_client(&tx) {
        // Same reasoning as the host-side disconnect above: the socket
        // closing doesn't mean the P2P session is over, so no `Bye`.
        tracing::info!(%session_id, "session left to p2p after signaling loss");
    }
    registry.watch_owner(&tx, None);
    for host_id in freed_hosts {
        notify_device_owners(db, registry, &host_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> SocketAddr {
        "127.0.0.1:5555".parse().unwrap()
    }

    #[test]
    fn ceremony_fresh_respects_ttl() {
        let t0 = Instant::now();
        assert!(ceremony_fresh(t0, t0));
        assert!(ceremony_fresh(
            t0,
            t0 + PASSKEY_CEREMONY_TTL - Duration::from_secs(1)
        ));
        assert!(!ceremony_fresh(t0, t0 + PASSKEY_CEREMONY_TTL));
        assert!(!ceremony_fresh(
            t0,
            t0 + PASSKEY_CEREMONY_TTL + Duration::from_secs(1)
        ));
    }

    #[test]
    fn message_budget_allows_burst_then_refills() {
        let t0 = Instant::now();
        let mut budget = MessageBudget::new(MESSAGE_BURST, MESSAGE_REFILL_PER_SEC, t0);
        for _ in 0..MESSAGE_BURST {
            assert!(budget.take_at(t0));
        }
        assert!(!budget.take_at(t0));
        let t1 = t0 + Duration::from_secs(1);
        for _ in 0..10 {
            assert!(budget.take_at(t1));
        }
        assert!(!budget.take_at(t1));
    }

    #[test]
    fn client_ip_prefers_x_real_ip_over_socket() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", " 203.0.113.7 ".parse().unwrap());
        assert_eq!(
            client_ip(&headers, peer(), true),
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn client_ip_falls_back_to_socket_on_garbage_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "not-an-ip".parse().unwrap());
        assert_eq!(client_ip(&headers, peer(), true), peer().ip());
    }

    #[test]
    fn client_ip_uses_socket_without_header() {
        assert_eq!(client_ip(&HeaderMap::new(), peer(), true), peer().ip());
    }

    #[test]
    fn client_ip_ignores_x_real_ip_without_trusted_proxy() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "203.0.113.7".parse().unwrap());
        assert_eq!(client_ip(&headers, peer(), false), peer().ip());
    }

    fn anonymous_session(db: &Db, now: i64) -> (Option<ClientSession>, String, String) {
        let (owner_id, token_id, token) =
            owners::create_owner(db, "UA", now).expect("create owner");
        (
            Some(ClientSession {
                owner_id: owner_id.clone(),
                token_id,
                token: token.clone(),
            }),
            owner_id,
            token,
        )
    }

    #[test]
    fn switch_to_account_moves_devices_and_replaces_the_anonymous_token() {
        let db = Db::in_memory().expect("open in-memory db");
        let (mut session, anon, anon_token) = anonymous_session(&db, 10);
        db.insert_owner("account", 1).expect("account");
        db.insert_device("dev1", "h", "Mac", 1).expect("device");
        db.link_device(&anon, "dev1", 5).expect("link");
        db.set_alias(&anon, "dev1", Some("Work")).expect("alias");

        let token = switch_to_account(&db, &mut session, "account", "UA2", 20).expect("switch");

        assert_eq!(
            session.as_ref().map(|s| s.owner_id.as_str()),
            Some("account")
        );
        assert_eq!(
            db.token_by_hash(&crate::devices::hash_secret(&token))
                .expect("lookup")
                .map(|(owner, _)| owner),
            Some("account".to_string())
        );
        assert_eq!(
            db.token_by_hash(&crate::devices::hash_secret(&anon_token))
                .expect("lookup"),
            None
        );
        assert!(db.devices_for_owner(&anon).expect("anon").is_empty());
        assert_eq!(db.webauthn_user_id(&anon).expect("anon gone"), None);
        let moved = db.devices_for_owner("account").expect("account devices");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].alias.as_deref(), Some("Work"));
    }

    #[test]
    fn switch_to_account_keeps_an_account_owner_and_drops_only_the_current_token() {
        let db = Db::in_memory().expect("open in-memory db");
        let (mut session, other_account, old_token) = anonymous_session(&db, 10);
        db.insert_passkey("pk", &other_account, "cred", "{}", "", 1)
            .expect("passkey");
        let (_, other_token) =
            owners::issue_token(&db, &other_account, "UA", 11).expect("second token");
        db.insert_owner("account", 1).expect("account");
        db.insert_device("dev1", "h", "Mac", 1).expect("device");
        db.link_device(&other_account, "dev1", 5).expect("link");

        switch_to_account(&db, &mut session, "account", "UA2", 20).expect("switch");

        assert_eq!(db.devices_for_owner(&other_account).expect("devs").len(), 1);
        assert!(db.devices_for_owner("account").expect("devs").is_empty());
        let hash = crate::devices::hash_secret;
        assert_eq!(db.token_by_hash(&hash(&old_token)).expect("old"), None);
        assert!(db
            .token_by_hash(&hash(&other_token))
            .expect("kept")
            .is_some());
        assert_eq!(db.passkeys_for_owner(&other_account).expect("pk").len(), 1);
    }

    #[test]
    fn switch_to_account_without_a_session_or_to_the_same_owner_issues_a_new_token() {
        let db = Db::in_memory().expect("open in-memory db");
        db.insert_owner("account", 1).expect("account");
        let mut none = None;
        let token = switch_to_account(&db, &mut none, "account", "UA", 20).expect("switch");
        assert!(none.is_some());
        assert!(!token.is_empty());

        let (mut session, same, old_token) = anonymous_session(&db, 10);
        let new_token = switch_to_account(&db, &mut session, &same, "UA", 30).expect("switch");
        assert_ne!(new_token, old_token);
        let tokens = db.tokens_for_owner(&same).expect("tokens");
        assert_eq!(tokens.len(), 1, "old token deleted, new one issued");
    }

    // --- AdLogin (слайс AD, D94) ---

    use crate::ad::fake::FakeDirectory;
    use crate::ad::AdUser;
    use crate::mail::DisabledMailer;

    struct AdHarness {
        db: Db,
        registry: Registry,
        mailer: SharedMailer,
        codes: EmailCodes,
        email_limiter: IpLimiter,
        login_limiter: IpLimiter,
        session: Option<ClientSession>,
        tx: Tx,
        rx: tokio::sync::mpsc::Receiver<SignalMessage>,
        ip: IpAddr,
    }

    impl AdHarness {
        fn new() -> Self {
            let (tx, rx, _kill) = Tx::channel();
            Self {
                db: Db::in_memory().expect("db"),
                registry: Registry::new(),
                mailer: std::sync::Arc::new(DisabledMailer),
                codes: EmailCodes::new(),
                email_limiter: IpLimiter::new(5, Duration::from_secs(3600)),
                login_limiter: IpLimiter::new(1, Duration::from_secs(3600)),
                session: None,
                tx,
                rx,
                ip: "10.0.0.1".parse().expect("ip"),
            }
        }

        async fn login(
            &mut self,
            directory: Option<&SharedDirectory>,
            login: &str,
            password: &str,
        ) -> SignalMessage {
            let deps = AccountDeps {
                mailer: &self.mailer,
                email_codes: &self.codes,
                email_code_limiter: &self.email_limiter,
                login_limiter: &self.login_limiter,
                lan_hub: false,
                admin_emails: &[],
                ad: directory,
                ad_confirm: false,
            };
            handle_ad_login(
                deps,
                &self.db,
                &self.registry,
                &mut self.session,
                self.ip,
                "UA",
                &self.tx,
                login,
                password,
            )
            .await;
            self.rx.try_recv().expect("a reply")
        }
    }

    fn ivan(guid: &str, sam: &str, name: Option<&str>) -> Result<AdUser, AdError> {
        Ok(AdUser {
            guid: guid.to_string(),
            sam: sam.to_string(),
            display_name: name.map(str::to_string),
        })
    }

    #[tokio::test]
    async fn ad_login_creates_owner_row_and_token_then_reuses_the_owner() {
        let fake = FakeDirectory::new(ivan("g1", "ivan", Some("Иван")));
        let directory: SharedDirectory = fake.clone();
        let mut h = AdHarness::new();
        // Лимит большой, чтобы повторные входы не упирались в него.
        h.login_limiter = IpLimiter::new(10, Duration::from_secs(3600));

        let first = h.login(Some(&directory), "ivan", "pw").await;
        let SignalMessage::Authenticated {
            token: Some(token),
            ad_login: true,
            lan_hub: false,
            ad_user,
            ..
        } = first
        else {
            panic!("expected Authenticated with ad_login, got {first:?}");
        };
        assert_eq!(ad_user.as_deref(), Some("Иван"));
        let owner = h.session.as_ref().expect("session").owner_id.clone();
        assert_eq!(
            h.db.token_by_hash(&crate::devices::hash_secret(&token))
                .expect("lookup")
                .map(|(o, _)| o),
            Some(owner.clone())
        );
        let row = h.db.ad_user("g1").expect("row").expect("row");
        assert_eq!((row.0.as_str(), row.1.as_deref()), ("ivan", Some("Иван")));

        // Новое соединение, тот же guid, сменились sam и displayName.
        *fake.result.lock().expect("fake") = ivan("g1", "ivan.p", Some("Иван П."));
        h.session = None;
        let second = h.login(Some(&directory), "ivan.p", "pw").await;
        assert!(matches!(second, SignalMessage::Authenticated { .. }));
        assert_eq!(h.session.as_ref().expect("session").owner_id, owner);
        let row = h.db.ad_user("g1").expect("row").expect("row");
        assert_eq!(
            (row.0.as_str(), row.1.as_deref()),
            ("ivan.p", Some("Иван П."))
        );
    }

    #[tokio::test]
    async fn ad_login_rejected_spends_the_limiter_token() {
        let fake = FakeDirectory::new(Err(AdError::Rejected));
        let directory: SharedDirectory = fake.clone();
        let mut h = AdHarness::new();

        let reply = h.login(Some(&directory), "ivan", "bad").await;
        assert!(
            matches!(&reply, SignalMessage::Error { message } if message.contains("wrong login")),
            "{reply:?}"
        );
        assert!(h.session.is_none());
        assert!(!h.login_limiter.check(h.ip), "токен потрачен");
        let blocked = h.login(Some(&directory), "ivan", "bad").await;
        assert!(
            matches!(&blocked, SignalMessage::Error { message } if message == "too many attempts")
        );
        assert_eq!(fake.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ad_login_unavailable_refunds_the_limiter_token() {
        let fake = FakeDirectory::new(Err(AdError::Unavailable));
        let directory: SharedDirectory = fake.clone();
        let mut h = AdHarness::new();

        let reply = h.login(Some(&directory), "ivan", "pw").await;
        assert!(
            matches!(&reply, SignalMessage::Error { message } if message.contains("unavailable")),
            "{reply:?}"
        );
        assert!(h.login_limiter.check(h.ip), "токен возвращён");
        assert!(h.session.is_none());
    }

    #[tokio::test]
    async fn ad_login_empty_or_oversized_input_never_reaches_the_directory() {
        let fake = FakeDirectory::new(ivan("g1", "ivan", None));
        let directory: SharedDirectory = fake.clone();
        let long_login = "a".repeat(ad::MAX_LOGIN_CHARS + 1);
        let long_password = "p".repeat(ad::MAX_PASSWORD_CHARS + 1);
        for (login, password) in [
            ("", "pw"),
            ("ivan", ""),
            ("   ", "pw"),
            (long_login.as_str(), "pw"),
            ("ivan", long_password.as_str()),
        ] {
            let mut h = AdHarness::new();
            let reply = h.login(Some(&directory), login, password).await;
            assert!(
                matches!(&reply, SignalMessage::Error { message } if message.contains("wrong login")),
                "{reply:?}"
            );
            assert!(h.session.is_none());
        }
        assert_eq!(fake.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ad_login_is_an_error_when_the_mode_is_off() {
        let mut h = AdHarness::new();
        let reply = h.login(None, "ivan", "pw").await;
        assert!(
            matches!(&reply, SignalMessage::Error { message } if message.contains("disabled")),
            "{reply:?}"
        );
        assert!(h.login_limiter.check(h.ip), "без AD токен не тратится");
    }
    // --- AD-1b: общий список, выключенные сообщения, ForgetDevice для всех ---

    #[tokio::test]
    async fn ad_login_links_every_existing_host_and_a_relogin_does_not_duplicate() {
        let fake = FakeDirectory::new(ivan("g1", "ivan", None));
        let directory: SharedDirectory = fake.clone();
        let mut h = AdHarness::new();
        h.login_limiter = IpLimiter::new(10, Duration::from_secs(3600));
        h.db.insert_device("d1", "h", "PC1", 5).expect("d1");
        h.db.insert_device("d2", "h", "PC2", 6).expect("d2");

        let first = h.login(Some(&directory), "ivan", "pw").await;
        let SignalMessage::Authenticated { devices, .. } = first else {
            panic!("expected Authenticated, got {first:?}");
        };
        let ids: Vec<_> = devices.iter().map(|d| d.device_id.as_str()).collect();
        assert_eq!(ids, ["d1", "d2"]);
        let owner = h.session.as_ref().expect("session").owner_id.clone();
        // Личный алиас живёт на привязке и не затирается повторным входом.
        h.db.set_alias(&owner, "d1", Some("Бухгалтерия"))
            .expect("alias");

        h.session = None;
        let again = h.login(Some(&directory), "ivan", "pw").await;
        let SignalMessage::Authenticated { devices, .. } = again else {
            panic!("expected Authenticated, got {again:?}");
        };
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].alias.as_deref(), Some("Бухгалтерия"));
        assert_eq!(h.db.devices_for_owner(&owner).expect("devices").len(), 2);
    }

    #[tokio::test]
    async fn ad_login_of_another_user_on_the_same_connection_keeps_the_first_owner() {
        let fake = FakeDirectory::new(ivan("g1", "ivan", None));
        let directory: SharedDirectory = fake.clone();
        let mut h = AdHarness::new();
        h.login_limiter = IpLimiter::new(10, Duration::from_secs(3600));
        h.login(Some(&directory), "ivan", "pw").await;
        let first_owner = h.session.as_ref().expect("session").owner_id.clone();

        *fake.result.lock().expect("fake") = ivan("g2", "petr", None);
        h.login(Some(&directory), "petr", "pw").await;

        let second_owner = h.session.as_ref().expect("session").owner_id.clone();
        assert_ne!(first_owner, second_owner);
        assert!(
            h.db.ad_user("g1").expect("row").is_some(),
            "учётка первого не слита и не удалена"
        );
        let rows = h.db.admin_owner_rows().expect("owners");
        assert_eq!(rows.len(), 2);
    }

    #[tokio::test]
    async fn ad_user_is_sent_after_login_and_after_client_auth_with_the_token() {
        let fake = FakeDirectory::new(ivan("g1", "ivan", Some("Иван Петров")));
        let directory: SharedDirectory = fake.clone();
        let mut h = AdHarness::new();
        h.login(Some(&directory), "ivan", "pw").await;
        // Повторное соединение с тем же токеном: `ClientAuth` -> `announce_owner`.
        let flags = Flags {
            lan_hub: false,
            ad_login: true,
        };
        announce_owner(&h.db, &h.registry, &h.session, flags, &h.tx);
        let SignalMessage::Authenticated { ad_user, .. } = h.rx.try_recv().expect("reply") else {
            panic!("expected Authenticated");
        };
        assert_eq!(ad_user.as_deref(), Some("Иван Петров"));

        // Без displayName -- логин.
        *fake.result.lock().expect("fake") = ivan("g2", "petr", None);
        h.session = None;
        h.login_limiter = IpLimiter::new(10, Duration::from_secs(3600));
        let SignalMessage::Authenticated { ad_user, .. } =
            h.login(Some(&directory), "petr", "pw").await
        else {
            panic!("expected Authenticated");
        };
        assert_eq!(ad_user.as_deref(), Some("petr"));
    }

    #[test]
    fn ad_user_is_none_for_a_plain_owner() {
        let db = Db::in_memory().expect("db");
        db.insert_owner("plain", 1).expect("owner");
        let registry = Registry::new();
        let (tx, mut rx, _kill) = Tx::channel();
        let flags = Flags {
            lan_hub: false,
            ad_login: false,
        };
        send_authenticated(&db, &registry, "plain", "tok".to_string(), flags, &tx);
        let SignalMessage::Authenticated { ad_user, .. } = rx.try_recv().expect("reply") else {
            panic!("expected Authenticated");
        };
        assert_eq!(ad_user, None);
    }

    #[test]
    fn disabled_in_domain_mode_covers_exactly_the_owner_creating_messages() {
        use proto::signal::EmailCodePurpose;
        let disabled = [
            SignalMessage::Join { pin: "1".into() },
            SignalMessage::PasskeyRegisterStart,
            SignalMessage::PasskeyRegisterFinish {
                credential: "{}".into(),
            },
            SignalMessage::PasskeyLoginStart,
            SignalMessage::PasskeyLoginFinish {
                credential: "{}".into(),
            },
            SignalMessage::EmailCodeRequest {
                email: "a@b.c".into(),
            },
            SignalMessage::EmailCodeConfirm {
                email: "a@b.c".into(),
                code: "1".into(),
                password: "p".into(),
                purpose: Some(EmailCodePurpose::Register),
            },
            SignalMessage::PasswordLogin {
                email: "a@b.c".into(),
                password: "p".into(),
            },
            SignalMessage::EmailChange {
                email: "a@b.c".into(),
                code: "1".into(),
                password: "p".into(),
            },
            SignalMessage::AddManualDevice {
                name: "n".into(),
                mac: "m".into(),
                network: "10.0.0.0".into(),
                prefix: 24,
            },
            SignalMessage::AddRouterWaker {
                name: "n".into(),
                network: "10.0.0.0".into(),
                prefix: 24,
            },
        ];
        for msg in &disabled {
            assert!(disabled_in_domain_mode(msg), "{msg:?}");
        }
        let allowed = [
            SignalMessage::ClientAuth { token: None },
            SignalMessage::ListDevices,
            SignalMessage::AdLogin {
                login: "a".into(),
                password: "p".into(),
            },
            SignalMessage::SignOut,
            SignalMessage::ConnectDevice {
                device_id: "d".into(),
            },
            SignalMessage::ForgetDevice {
                device_id: "d".into(),
            },
        ];
        for msg in &allowed {
            assert!(!disabled_in_domain_mode(msg), "{msg:?}");
        }
    }

    /// Хост в реестре; приёмник возвращается, чтобы канал оставался живым.
    fn host_online(
        registry: &Registry,
        host_id: &str,
    ) -> (Tx, tokio::sync::mpsc::Receiver<SignalMessage>) {
        let (host_tx, host_rx, _kill) = Tx::channel();
        registry.register_host(
            host_id.to_string(),
            "PC".into(),
            host_tx.clone(),
            None,
            false,
        );
        (host_tx, host_rx)
    }

    #[test]
    fn forget_device_for_all_removes_an_offline_host_for_every_owner() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        db.insert_device("d1", "h", "PC1", 1).expect("device");
        db.ad_login_owner("g1", "ivan", None, "o1", 1).expect("o1");
        db.ad_login_owner("g2", "petr", None, "o2", 1).expect("o2");
        db.link_all_devices_to_owner("o1", 2).expect("link");
        db.link_all_devices_to_owner("o2", 2).expect("link");
        let (tx1, mut rx1, _k1) = Tx::channel();
        let (tx2, mut rx2, _k2) = Tx::channel();
        registry.watch_owner(&tx1, Some("o1"));
        registry.watch_owner(&tx2, Some("o2"));

        forget_device_for_all(&db, &registry, "o1", "d1", &tx1);

        assert!(db.device("d1").expect("lookup").is_none());
        assert!(db.devices_for_owner("o1").expect("devices").is_empty());
        assert!(db.devices_for_owner("o2").expect("devices").is_empty());
        for rx in [&mut rx1, &mut rx2] {
            let Ok(SignalMessage::Devices { devices }) = rx.try_recv() else {
                panic!("expected Devices");
            };
            assert!(devices.is_empty());
        }
    }

    #[test]
    fn forget_device_for_all_refuses_an_online_host_and_a_foreign_one() {
        let db = Db::in_memory().expect("db");
        let registry = Registry::new();
        db.insert_device("d1", "h", "PC1", 1).expect("device");
        db.insert_owner("o1", 1).expect("o1");
        db.insert_owner("o2", 1).expect("o2");
        db.link_device("o1", "d1", 2).expect("link");
        let (tx, mut rx, _kill) = Tx::channel();
        let _host = host_online(&registry, "d1");

        forget_device_for_all(&db, &registry, "o1", "d1", &tx);
        assert!(
            matches!(rx.try_recv(), Ok(SignalMessage::Error { message }) if message == "device is online")
        );
        assert!(db.device("d1").expect("lookup").is_some());
        assert_eq!(db.devices_for_owner("o1").expect("devices").len(), 1);

        // Не привязанное к владельцу устройство не удалить.
        forget_device_for_all(&db, &registry, "o2", "d1", &tx);
        assert!(
            matches!(rx.try_recv(), Ok(SignalMessage::Error { message }) if message == "device not linked")
        );
        assert!(db.device("d1").expect("lookup").is_some());
    }

    #[test]
    fn insert_session_logged_writes_actor_only_for_ad_owners() {
        let db = Db::in_memory().expect("db");
        db.ad_login_owner("g1", "ivan", Some("Иван"), "o-ad", 1)
            .expect("ad owner");
        db.insert_owner("o-plain", 1).expect("plain owner");

        insert_session_logged(&db, "s1", "d1", Some("o-ad"), "device", "UA");
        insert_session_logged(&db, "s2", "d1", Some("o-plain"), "pin", "UA");
        insert_session_logged(&db, "s3", "d1", None, "pin", "UA");

        assert_eq!(
            db.session_actor("s1").expect("s1"),
            Some(Some("ivan (Иван)".to_string()))
        );
        assert_eq!(db.session_actor("s2").expect("s2"), Some(None));
        assert_eq!(db.session_actor("s3").expect("s3"), Some(None));
    }
}
