use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use proto::signal::{ByeReason, DeviceCredentials, IceCandidate, Role, SignalMessage};
use rcdesk_server::app::{Liveness, NEW_DEVICE_BURST, NEW_OWNER_BURST};
use rcdesk_server::db::Db;
use rcdesk_server::ice::IceConfig;
use rcdesk_server::registry::Registry;
use rcdesk_server::ws::MAX_MESSAGE_BYTES;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

const TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for the next message in `recv`. Generous: on a loaded CI
/// runner a reply behind password hashing (debug build, tests in parallel)
/// can take more than `TIMEOUT` (flake `recv timed out` 2026-10-25, 2026-10-27).
const RECV_TIMEOUT: Duration = Duration::from_secs(10);
/// Used where a test asserts the server stays *silent* (slice 3.5a: no
/// `Bye` for a signaling-only disconnect, no `Error` for a stale `Bye`) --
/// short because we're waiting for a negative to hold, not for an event.
const SILENCE_TIMEOUT: Duration = Duration::from_millis(300);

/// Boots the signaling app on an OS-assigned port and returns its ws:// URL.
async fn spawn_server() -> String {
    spawn_server_with_db().await.0
}

/// Like `spawn_server`, but also hands back a handle to the server's
/// database, for tests that need state the wire protocol can't create
/// (a second token for the same owner).
async fn spawn_server_with_db() -> (String, Db) {
    spawn_full(IceConfig::from_env(), Liveness::default()).await
}

/// Like `spawn_server`, with explicit ICE config and keepalive parameters.
async fn spawn_server_with(ice: IceConfig, liveness: Liveness) -> String {
    spawn_full(ice, liveness).await.0
}

async fn spawn_full(ice: IceConfig, liveness: Liveness) -> (String, Db) {
    spawn_full_with_global(
        ice,
        liveness,
        rcdesk_server::ip_limit::GlobalLimiter::new(
            rcdesk_server::app::PIN_GLOBAL_BURST,
            rcdesk_server::app::PIN_GLOBAL_REFILL,
        ),
    )
    .await
}

async fn spawn_full_with_global(
    ice: IceConfig,
    liveness: Liveness,
    global: rcdesk_server::ip_limit::GlobalLimiter,
) -> (String, Db) {
    spawn_with_mailer(
        ice,
        liveness,
        global,
        std::sync::Arc::new(rcdesk_server::mail::DisabledMailer),
    )
    .await
}

async fn spawn_with_mailer(
    ice: IceConfig,
    liveness: Liveness,
    global: rcdesk_server::ip_limit::GlobalLimiter,
    mailer: rcdesk_server::mail::SharedMailer,
) -> (String, Db) {
    spawn_with_admins(ice, liveness, global, mailer, Vec::new()).await
}

async fn spawn_with_admins(
    ice: IceConfig,
    liveness: Liveness,
    global: rcdesk_server::ip_limit::GlobalLimiter,
    mailer: rcdesk_server::mail::SharedMailer,
    admin_emails: Vec<String>,
) -> (String, Db) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let registry = Registry::new();
    let db = Db::in_memory().expect("open in-memory db");
    let db_handle = db.clone();
    let webauthn = rcdesk_server::passkeys::build_webauthn("localhost", "http://localhost:5173")
        .expect("build webauthn");
    rcdesk_server::app::spawn_pin_rotation(registry.clone(), liveness.pin_ttl);
    tokio::spawn(async move {
        axum::serve(
            listener,
            rcdesk_server::app::app_full(
                registry,
                ice,
                db,
                webauthn,
                mailer,
                liveness,
                global,
                admin_emails,
            )
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    (format!("ws://{addr}/ws"), db_handle)
}

async fn connect(url: &str) -> WsStream {
    let (stream, _response) = timeout(TIMEOUT, connect_async(url))
        .await
        .expect("connect timed out")
        .expect("connect failed");
    stream
}

async fn send(ws: &mut WsStream, msg: &SignalMessage) {
    let json = serde_json::to_string(msg).expect("serialize signal message");
    timeout(TIMEOUT, ws.send(Message::Text(json.into())))
        .await
        .expect("send timed out")
        .expect("send failed");
}

/// Reads the next `SignalMessage`, skipping WS control frames.
async fn recv(ws: &mut WsStream) -> SignalMessage {
    loop {
        let item = timeout(RECV_TIMEOUT, ws.next())
            .await
            .expect("recv timed out")
            .expect("stream ended before a message arrived")
            .expect("websocket transport error");
        match item {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("parse signal message")
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected non-text frame: {other:?}"),
        }
    }
}

/// Asserts no message arrives on `ws` within `dur`. Used to check the
/// server stays silent about something (see `SILENCE_TIMEOUT`).
async fn expect_silence(ws: &mut WsStream, dur: Duration) {
    if let Ok(item) = timeout(dur, ws.next()).await {
        match item {
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Text(text))) => panic!("expected silence, got {text}"),
            Some(Ok(other)) => panic!("expected silence, got {other:?}"),
            Some(Err(err)) => panic!("expected silence, got transport error {err:?}"),
            None => {}
        }
    }
}

/// Like `expect_silence`, but for a client that is already an owner: presence
/// pushes (`Devices`) are fine, a `Bye`/`Error` is not.
async fn expect_no_bye(ws: &mut WsStream, dur: Duration) {
    let deadline = tokio::time::Instant::now() + dur;
    while let Ok(item) = tokio::time::timeout_at(deadline, ws.next()).await {
        match item {
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Text(text))) => {
                match serde_json::from_str(&text).expect("parse signal message") {
                    SignalMessage::Devices { .. } => {}
                    other => panic!("expected no Bye/Error, got {other:?}"),
                }
            }
            Some(Ok(other)) => panic!("expected silence, got {other:?}"),
            Some(Err(err)) => panic!("expected silence, got transport error {err:?}"),
            None => return,
        }
    }
}

async fn hello(ws: &mut WsStream, role: Role) {
    send(
        ws,
        &SignalMessage::Hello {
            role,
            version: "0.1.0".to_string(),
        },
    )
    .await;
}

/// Sends `ClientAuth { token }` and returns the `Authenticated` response's
/// own token (`None` = anonymous connection, no owner) and device list.
async fn client_auth(
    ws: &mut WsStream,
    token: Option<String>,
) -> (Option<String>, Vec<proto::signal::DeviceEntry>) {
    send(ws, &SignalMessage::ClientAuth { token }).await;
    match recv(ws).await {
        SignalMessage::Authenticated { token, devices, .. } => (token, devices),
        other => panic!("expected authenticated, got {other:?}"),
    }
}

/// Makes the connection an owner by an action that needs one and leaves no
/// side effects on the device list (`AddRouterWaker` for an unknown network):
/// reads the `Authenticated` with the fresh token, then the refusal.
async fn become_owner(ws: &mut WsStream) -> String {
    send(
        ws,
        &SignalMessage::AddRouterWaker {
            name: "Probe".to_string(),
            network: "0.0.0.0".to_string(),
            prefix: 0,
        },
    )
    .await;
    let (token, _) = expect_authenticated_with_token(ws).await;
    expect_error(ws, "unknown network").await;
    token
}

/// `ClientAuth` followed by, if the server answered anonymously, a lazy
/// owner creation (`become_owner`). Returns the connection's token and the
/// device list known after `ClientAuth`.
async fn client_auth_owner(
    ws: &mut WsStream,
    token: Option<String>,
) -> (String, Vec<proto::signal::DeviceEntry>) {
    let (token, devices) = client_auth(ws, token).await;
    match token {
        Some(token) => (token, devices),
        None => (become_owner(ws).await, devices),
    }
}

/// Reads the next message, which must be an `Authenticated` carrying a
/// token (lazy owner creation); returns the token and the device list.
async fn expect_authenticated_with_token(
    ws: &mut WsStream,
) -> (String, Vec<proto::signal::DeviceEntry>) {
    match recv(ws).await {
        SignalMessage::Authenticated {
            token: Some(token),
            devices,
            ..
        } => (token, devices),
        other => panic!("expected authenticated with a token, got {other:?}"),
    }
}

/// Boots the LAN-hub variant of the app (D47) and returns its ws:// URL.
async fn spawn_lan_hub_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let registry = Registry::new();
    let db = Db::in_memory().expect("open in-memory db");
    let webauthn = rcdesk_server::passkeys::build_webauthn("localhost", "http://localhost:5173")
        .expect("build webauthn");
    let mailer: rcdesk_server::mail::SharedMailer =
        std::sync::Arc::new(rcdesk_server::mail::DisabledMailer);
    tokio::spawn(async move {
        axum::serve(
            listener,
            rcdesk_server::app::lan_hub_app(registry, IceConfig::from_env(), db, webauthn, mailer)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    format!("ws://{addr}/ws")
}

/// Sends `ClientAuth` and returns `Authenticated.lan_hub`.
async fn client_auth_lan_hub_flag(url: &str) -> bool {
    let mut client = connect(url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::ClientAuth { token: None }).await;
    match recv(&mut client).await {
        SignalMessage::Authenticated { lan_hub, .. } => lan_hub,
        other => panic!("expected authenticated, got {other:?}"),
    }
}

#[tokio::test]
async fn regular_server_authenticated_has_lan_hub_false() {
    let url = spawn_server().await;
    assert!(!client_auth_lan_hub_flag(&url).await);
}

#[tokio::test]
async fn lan_hub_server_authenticated_has_lan_hub_true() {
    let url = spawn_lan_hub_server().await;
    assert!(client_auth_lan_hub_flag(&url).await);
}

/// Registers a host and joins it with one client. Returns the connections,
/// the shared session id, and the host's PIN (for tests that need to attempt
/// a second join).
async fn host_and_joined_client(url: &str) -> (WsStream, WsStream, String, String) {
    let mut host = connect(url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let pin = match recv(&mut host).await {
        SignalMessage::Registered { pin, .. } => pin,
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin: pin.clone() }).await;
    let session_id = match recv(&mut client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    // An anonymous joiner becomes an owner lazily: token + device list follow.
    expect_authenticated_with_token(&mut client).await;
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }

    (host, client, session_id, pin)
}

// (a) host registers, receives a 6-digit PIN.
#[tokio::test]
async fn host_registers_and_receives_six_digit_pin() {
    let url = spawn_server().await;
    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;

    match recv(&mut host).await {
        SignalMessage::Registered {
            host_id,
            pin,
            ice_servers,
            ..
        } => {
            assert_eq!(host_id.len(), 16);
            assert_eq!(pin.len(), 6);
            assert!(pin.chars().all(|c| c.is_ascii_digit()));
            assert!(!ice_servers.is_empty());
            assert!(ice_servers[0].urls[0].starts_with("stun:"));
        }
        other => panic!("expected registered, got {other:?}"),
    }
}

// (b) client joins with the right PIN: gets Joined with the host name, host
// gets PeerJoined with the same session id.
#[tokio::test]
async fn client_join_succeeds_and_host_is_notified() {
    let url = spawn_server().await;
    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (pin, host_id) = match recv(&mut host).await {
        SignalMessage::Registered { pin, host_id, .. } => (pin, host_id),
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin }).await;

    let (session_id_client, joined_ice_servers) = match recv(&mut client).await {
        SignalMessage::Joined {
            session_id,
            host_name,
            ice_servers,
            device_id,
            awaiting_consent,
        } => {
            assert!(!awaiting_consent, "PIN-вход: окна согласия нет");
            assert_eq!(host_name, "My Mac");
            assert!(!ice_servers.is_empty());
            assert!(ice_servers[0].urls[0].starts_with("stun:"));
            // Slice 3.5b: `Joined.device_id` is the host's persistent id
            // (every registered host is one since slice 3.1), so the client
            // can reconnect to the same device without a PIN later.
            assert_eq!(device_id, Some(host_id));
            (session_id, ice_servers)
        }
        other => panic!("expected joined, got {other:?}"),
    };

    match recv(&mut host).await {
        SignalMessage::PeerJoined {
            session_id,
            ice_servers,
            view_only,
            consent_from,
        } => {
            assert_eq!(consent_from, None);
            assert!(!view_only, "анонимный PIN: флаг пары не применяется");
            assert_eq!(session_id, session_id_client);
            assert!(!ice_servers.is_empty());
            assert_eq!(ice_servers, joined_ice_servers);
        }
        other => panic!("expected peer_joined, got {other:?}"),
    }
}

// (c) Offer/Answer/Ice are forwarded between the two sides of a session.
/// Slice 4.6b: `Bye.reason` from the host reaches the client as is, and a
/// reasonless `Bye` from the client reaches the host without one.
#[tokio::test]
async fn bye_reason_is_forwarded_as_is() {
    let url = spawn_server().await;
    let (mut host, mut client, session_id, _pin) = host_and_joined_client(&url).await;
    send(
        &mut host,
        &SignalMessage::Bye {
            session_id: session_id.clone(),
            reason: Some(ByeReason::DisplayUnavailable),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Bye {
            session_id: sid,
            reason,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(reason, Some(ByeReason::DisplayUnavailable));
        }
        other => panic!("expected bye, got {other:?}"),
    }

    let (mut host, mut client, session_id, _pin) = host_and_joined_client(&url).await;
    send(
        &mut client,
        &SignalMessage::Bye {
            session_id: session_id.clone(),
            reason: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Bye { reason, .. } => assert_eq!(reason, None),
        other => panic!("expected bye, got {other:?}"),
    }
}

#[tokio::test]
async fn offer_answer_and_ice_are_forwarded_between_session_peers() {
    let url = spawn_server().await;
    let (mut host, mut client, session_id, _pin) = host_and_joined_client(&url).await;

    send(
        &mut host,
        &SignalMessage::Offer {
            session_id: session_id.clone(),
            sdp: "offer-sdp".to_string(),
            // Slice 3.2e: `auth` is relayed opaquely, same as `sdp` -- the
            // server never interprets it, only forwards it.
            auth: Some("t".to_string()),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Offer {
            session_id: sid,
            sdp,
            auth,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(sdp, "offer-sdp");
            assert_eq!(auth, Some("t".to_string()));
        }
        other => panic!("expected offer, got {other:?}"),
    }

    send(
        &mut client,
        &SignalMessage::Answer {
            session_id: session_id.clone(),
            sdp: "answer-sdp".to_string(),
            auth: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Answer {
            session_id: sid,
            sdp,
            auth,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(sdp, "answer-sdp");
            assert_eq!(auth, None);
        }
        other => panic!("expected answer, got {other:?}"),
    }

    let candidate = IceCandidate {
        candidate: "candidate:1 1 UDP 2130706431 10.0.0.1 12345 typ host".to_string(),
        sdp_mid: Some("0".to_string()),
        sdp_mline_index: Some(0),
    };

    send(
        &mut host,
        &SignalMessage::Ice {
            session_id: session_id.clone(),
            candidate: candidate.clone(),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Ice {
            session_id: sid,
            candidate: c,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(c, candidate);
        }
        other => panic!("expected ice, got {other:?}"),
    }

    send(
        &mut client,
        &SignalMessage::Ice {
            session_id: session_id.clone(),
            candidate: candidate.clone(),
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Ice {
            session_id: sid,
            candidate: c,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(c, candidate);
        }
        other => panic!("expected ice, got {other:?}"),
    }
}

// Slice 3.2c: AuthRequired/PakeStart/AuthFailed are forwarded between the
// two sides of a session, same as Offer/Ice -- the server never interprets
// their `payload`.
#[tokio::test]
async fn auth_required_pake_start_and_auth_failed_are_forwarded_between_session_peers() {
    let url = spawn_server().await;
    let (mut host, mut client, session_id, _pin) = host_and_joined_client(&url).await;

    send(
        &mut host,
        &SignalMessage::AuthRequired {
            session_id: session_id.clone(),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::AuthRequired { session_id: sid } => assert_eq!(sid, session_id),
        other => panic!("expected auth_required, got {other:?}"),
    }

    send(
        &mut client,
        &SignalMessage::PakeStart {
            session_id: session_id.clone(),
            payload: "client-credential-request".to_string(),
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::PakeStart {
            session_id: sid,
            payload,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(payload, "client-credential-request");
        }
        other => panic!("expected pake_start, got {other:?}"),
    }

    send(
        &mut host,
        &SignalMessage::AuthFailed {
            session_id: session_id.clone(),
            retry_after_secs: Some(30),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::AuthFailed {
            session_id: sid,
            retry_after_secs,
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(retry_after_secs, Some(30));
        }
        other => panic!("expected auth_failed, got {other:?}"),
    }
}

// (d) unknown PIN -> Error{"unknown pin"}.
#[tokio::test]
async fn join_with_unknown_pin_returns_error() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(
        &mut client,
        &SignalMessage::Join {
            pin: "000000".to_string(),
        },
    )
    .await;

    match recv(&mut client).await {
        SignalMessage::Error { message } => assert_eq!(message, "unknown pin"),
        other => panic!("expected error, got {other:?}"),
    }
}

// (e) a second client trying to join an already-busy host -> Error{"host busy"}.
#[tokio::test]
async fn second_client_on_busy_host_gets_error() {
    let url = spawn_server().await;
    let (_host, _client, _session_id, pin) = host_and_joined_client(&url).await;

    let mut second_client = connect(&url).await;
    hello(&mut second_client, Role::Client).await;
    send(&mut second_client, &SignalMessage::Join { pin }).await;

    match recv(&mut second_client).await {
        SignalMessage::Error { message } => assert_eq!(message, "host busy"),
        other => panic!("expected error, got {other:?}"),
    }
}

async fn register_plain_host(url: &str) -> (WsStream, String) {
    let mut host = connect(url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let pin = match recv(&mut host).await {
        SignalMessage::Registered { pin, .. } => pin,
        other => panic!("expected registered, got {other:?}"),
    };
    (host, pin)
}

#[tokio::test]
async fn client_in_session_cannot_join_a_second_host() {
    let url = spawn_server().await;
    let (_host1, pin1) = register_plain_host(&url).await;
    let (_host2, pin2) = register_plain_host(&url).await;

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin: pin1 }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
    expect_authenticated_with_token(&mut client).await;
    send(&mut client, &SignalMessage::Join { pin: pin2.clone() }).await;
    match recv(&mut client).await {
        SignalMessage::Error { message } => assert_eq!(message, "already in session"),
        other => panic!("expected error, got {other:?}"),
    }

    let mut other_client = connect(&url).await;
    hello(&mut other_client, Role::Client).await;
    send(&mut other_client, &SignalMessage::Join { pin: pin2 }).await;
    match recv(&mut other_client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
}

// (f) client disconnects -> the P2P session is left running, so the host
// gets no `Bye` (slice 3.5a) -- but the registry still frees the host, so a
// new client can join with the same PIN. Joining may need a retry or two:
// the server processes the closed socket asynchronously, so there's a short
// window right after `drop` where the host still looks busy.
#[tokio::test]
async fn client_disconnect_frees_host_without_sending_bye() {
    let url = spawn_server().await;
    let (mut host, client, _session_id, pin) = host_and_joined_client(&url).await;

    drop(client);

    expect_silence(&mut host, SILENCE_TIMEOUT).await;

    let mut new_client = connect(&url).await;
    hello(&mut new_client, Role::Client).await;
    loop {
        send(&mut new_client, &SignalMessage::Join { pin: pin.clone() }).await;
        match recv(&mut new_client).await {
            SignalMessage::Joined { .. } => break,
            SignalMessage::Error { message } if message == "host busy" => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            other => panic!("expected joined or host busy, got {other:?}"),
        }
    }
}

// (g) the first message on a connection must be Hello, otherwise the server
// replies with an Error and closes the connection.
#[tokio::test]
async fn first_message_must_be_hello() {
    let url = spawn_server().await;
    let mut ws = connect(&url).await;
    send(
        &mut ws,
        &SignalMessage::Join {
            pin: "123456".to_string(),
        },
    )
    .await;

    match recv(&mut ws).await {
        SignalMessage::Error { message } => assert_eq!(message, "expected hello"),
        other => panic!("expected error, got {other:?}"),
    }

    match timeout(TIMEOUT, ws.next()).await.expect("recv timed out") {
        None => {}
        Some(Ok(Message::Close(_))) => {}
        Some(Err(_)) => {}
        other => panic!("expected the connection to close, got {other:?}"),
    }
}

// (h) a host that registers without device credentials (slice 3.1) is
// issued fresh ones, and its host_id is exactly the issued device_id.
#[tokio::test]
async fn host_without_device_credentials_is_issued_fresh_ones() {
    let url = spawn_server().await;
    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;

    match recv(&mut host).await {
        SignalMessage::Registered {
            host_id, device, ..
        } => {
            let device = device.expect("first registration issues device credentials");
            assert_eq!(host_id, device.device_id);
        }
        other => panic!("expected registered, got {other:?}"),
    }
}

// (i) presenting previously issued device credentials reconnects under the
// same host_id, and Registered.device is None (nothing new to save).
#[tokio::test]
async fn reconnecting_with_issued_credentials_reuses_host_id() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, credentials) = match recv(&mut host).await {
        SignalMessage::Registered {
            host_id, device, ..
        } => (
            host_id,
            device.expect("first registration issues device credentials"),
        ),
        other => panic!("expected registered, got {other:?}"),
    };
    drop(host);

    let mut host2 = connect(&url).await;
    hello(&mut host2, Role::Host).await;
    send(
        &mut host2,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: Some(credentials),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;

    match recv(&mut host2).await {
        SignalMessage::Registered {
            host_id: reused_host_id,
            device,
            ..
        } => {
            assert_eq!(reused_host_id, host_id);
            assert!(device.is_none());
        }
        other => panic!("expected registered, got {other:?}"),
    }
}

// (j) presenting the right device_id but the wrong secret is rejected.
#[tokio::test]
async fn reconnecting_with_wrong_secret_is_rejected() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let credentials = match recv(&mut host).await {
        SignalMessage::Registered { device, .. } => {
            device.expect("first registration issues device credentials")
        }
        other => panic!("expected registered, got {other:?}"),
    };
    drop(host);

    let mut host2 = connect(&url).await;
    hello(&mut host2, Role::Host).await;
    send(
        &mut host2,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: Some(DeviceCredentials {
                device_id: credentials.device_id,
                secret: format!("{}-wrong", credentials.secret),
            }),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;

    match recv(&mut host2).await {
        SignalMessage::Error { message } => assert_eq!(message, "invalid device credentials"),
        other => panic!("expected error, got {other:?}"),
    }
}

// (k) presenting a device_id the server has never heard of is rejected --
// e.g. the server's database was recreated.
#[tokio::test]
async fn reconnecting_with_unknown_device_id_is_rejected() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "My Mac".to_string(),
            device: Some(DeviceCredentials {
                device_id: "no-such-device".to_string(),
                secret: "whatever".to_string(),
            }),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;

    match recv(&mut host).await {
        SignalMessage::Error { message } => assert_eq!(message, "unknown device"),
        other => panic!("expected error, got {other:?}"),
    }
}

// (l) a second connection presenting the same device credentials displaces
// the first: the first gets Error{"replaced by a new connection"}, and the
// client of its active session gets no `Bye` (slice 3.5a: the P2P session
// is left running) -- the new connection still registers under the same
// host_id.
#[tokio::test]
async fn re_registering_same_device_displaces_old_connection_without_bye_to_its_client() {
    let url = spawn_server().await;

    let mut host1 = connect(&url).await;
    hello(&mut host1, Role::Host).await;
    send(
        &mut host1,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id1, pin1, credentials) = match recv(&mut host1).await {
        SignalMessage::Registered {
            host_id,
            pin,
            device,
            ..
        } => (
            host_id,
            pin,
            device.expect("first registration issues device credentials"),
        ),
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin: pin1.clone() }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    };
    expect_authenticated_with_token(&mut client).await;
    match recv(&mut host1).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }

    let mut host2 = connect(&url).await;
    hello(&mut host2, Role::Host).await;
    send(
        &mut host2,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: Some(credentials),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;

    match recv(&mut host1).await {
        SignalMessage::Error { message } => assert_eq!(message, "replaced by a new connection"),
        other => panic!("expected error, got {other:?}"),
    }
    expect_no_bye(&mut client, SILENCE_TIMEOUT).await;
    match recv(&mut host2).await {
        SignalMessage::Registered {
            host_id, device, ..
        } => {
            assert_eq!(host_id, host_id1);
            assert!(device.is_none());
        }
        other => panic!("expected registered, got {other:?}"),
    }
}

// S-8: после вытеснения старое соединение хоста закрывается сервером при
// первом же его сообщении, и его Bye не доходит до клиента сеанса.
#[tokio::test]
async fn displaced_host_connection_is_closed_and_cannot_bye_the_session() {
    let url = spawn_server().await;
    let mut old = connect(&url).await;
    hello(&mut old, Role::Host).await;
    send(
        &mut old,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (pin, credentials) = match recv(&mut old).await {
        SignalMessage::Registered { pin, device, .. } => (pin, device.expect("credentials")),
        other => panic!("expected registered, got {other:?}"),
    };
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    let session_id = match recv(&mut client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    expect_authenticated_with_token(&mut client).await;
    match recv(&mut old).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }

    let mut new = connect(&url).await;
    hello(&mut new, Role::Host).await;
    send(
        &mut new,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: Some(credentials),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    match recv(&mut old).await {
        SignalMessage::Error { message } => assert_eq!(message, "replaced by a new connection"),
        other => panic!("expected error, got {other:?}"),
    }
    match recv(&mut new).await {
        SignalMessage::Registered { .. } => {}
        other => panic!("expected registered, got {other:?}"),
    }

    send(
        &mut old,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    // сервер закрывает старый сокет: до закрытия допустим только Close/None
    loop {
        match timeout(RECV_TIMEOUT, old.next())
            .await
            .expect("close timed out")
        {
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
            Some(Ok(other)) => panic!("expected close, got {other:?}"),
        }
    }
    expect_no_bye(&mut client, SILENCE_TIMEOUT).await;
}

// (m) U1: a client with no saved token sends ClientAuth{token: None} and
// gets an anonymous `Authenticated` (no token, no devices); no owner is
// created -- owners appear lazily, on the first action that needs one.
#[tokio::test]
async fn client_auth_without_token_is_anonymous_and_creates_no_owner() {
    let (url, db) = spawn_server_with_db().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;

    let (token, devices) = client_auth(&mut client, None).await;

    assert_eq!(token, None);
    assert!(devices.is_empty());
    assert!(db.admin_owner_rows().expect("owners").is_empty());
}

// (n) presenting a previously issued token on a new connection is
// recognized: same token comes back.
#[tokio::test]
async fn client_auth_with_known_token_returns_same_token() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    let (token, _devices) = client_auth_owner(&mut client, None).await;
    drop(client);

    let mut client2 = connect(&url).await;
    hello(&mut client2, Role::Client).await;
    let (token2, _devices2) = client_auth_owner(&mut client2, Some(token.clone())).await;

    assert_eq!(token2, token);
}

// (o) an unrecognized token is not resurrected and does not create an owner:
// the connection is anonymous (`token: None`).
#[tokio::test]
async fn client_auth_with_unknown_token_is_anonymous_and_creates_no_owner() {
    let (url, db) = spawn_server_with_db().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;

    let (token, devices) = client_auth(&mut client, Some("not-a-real-token".to_string())).await;

    assert_eq!(token, None);
    assert!(devices.is_empty());
    assert!(db.admin_owner_rows().expect("owners").is_empty());
}

// (p) after ClientAuth, joining by PIN links the device to the owner: on a
// new connection, ClientAuth with the same token lists that device_id,
// online (the host is still connected).
#[tokio::test]
async fn joining_by_pin_after_client_auth_links_device_to_owner() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered {
            host_id,
            pin,
            device,
            ..
        } => {
            assert!(device.is_some());
            (host_id, pin)
        }
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    let (token, _devices) = client_auth_owner(&mut client, None).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    drop(client);

    let mut client2 = connect(&url).await;
    hello(&mut client2, Role::Client).await;
    let (_token2, devices) = client_auth_owner(&mut client2, Some(token)).await;

    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, host_id);
    assert!(devices[0].online);
}

// (q) ConnectDevice on a device linked to the authenticated owner starts a
// session: the client gets Joined, the host gets PeerJoined with the same
// session_id.
#[tokio::test]
async fn connect_device_starts_a_session_for_a_linked_device() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    };

    // First, link the device to an owner by joining once via PIN, then end
    // that session so the host is free for `ConnectDevice`.
    let mut linking_client = connect(&url).await;
    hello(&mut linking_client, Role::Client).await;
    let (token, _devices) = client_auth_owner(&mut linking_client, None).await;
    send(&mut linking_client, &SignalMessage::Join { pin }).await;
    let session_id = match recv(&mut linking_client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    send(
        &mut linking_client,
        &SignalMessage::Bye {
            session_id: session_id.clone(),
            reason: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Bye {
            session_id: sid, ..
        } => assert_eq!(sid, session_id),
        other => panic!("expected bye, got {other:?}"),
    }
    drop(linking_client);

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, Some(token)).await;
    send(
        &mut client,
        &SignalMessage::ConnectDevice {
            device_id: host_id.clone(),
        },
    )
    .await;

    let new_session_id = match recv(&mut client).await {
        SignalMessage::Joined {
            session_id,
            device_id,
            ..
        } => {
            // Slice 3.5b: `ConnectDevice`'s `Joined` carries back the same
            // `device_id` the client asked for.
            assert_eq!(device_id, Some(host_id));
            session_id
        }
        other => panic!("expected joined, got {other:?}"),
    };
    match recv(&mut host).await {
        SignalMessage::PeerJoined { session_id, .. } => assert_eq!(session_id, new_session_id),
        other => panic!("expected peer_joined, got {other:?}"),
    }
}

// (r) ConnectDevice for a device_id not linked to the authenticated owner ->
// Error{"device not linked"}.
#[tokio::test]
async fn connect_device_for_unlinked_device_returns_error() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;

    send(
        &mut client,
        &SignalMessage::ConnectDevice {
            device_id: "no-such-device".to_string(),
        },
    )
    .await;

    match recv(&mut client).await {
        SignalMessage::Error { message } => assert_eq!(message, "device not linked"),
        other => panic!("expected error, got {other:?}"),
    }
}

// (s) ConnectDevice for a linked device whose host has since disconnected ->
// Error{"device offline"}.
#[tokio::test]
async fn connect_device_for_offline_device_returns_error() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    // D34: linking the device pushes the busy state to the owner.
    recv_devices(&mut client).await;

    // Dropping the host no longer sends the client a `Bye` (slice 3.5a), so
    // there's nothing to wait on for the server to notice the closed socket
    // and remove the host from the registry. Retry `ConnectDevice` until
    // that's happened -- while it's still in flight the host looks busy
    // (its stale session hasn't been cleared yet), not offline.
    drop(host);
    // D34: the owner is told the device went offline.
    let devices = recv_devices(&mut client).await;
    assert!(!devices[0].online);
    let message = loop {
        send(
            &mut client,
            &SignalMessage::ConnectDevice {
                device_id: host_id.clone(),
            },
        )
        .await;
        match recv(&mut client).await {
            SignalMessage::Error { message } if message == "host busy" => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            SignalMessage::Error { message } => break message,
            other => panic!("expected error, got {other:?}"),
        }
    };
    assert_eq!(message, "device offline");
}

// (t) U1: ListDevices from an anonymous connection answers an empty list;
// ConnectDevice (needs an owner) -> Error{"not authenticated"}.
#[tokio::test]
async fn list_devices_is_empty_and_connect_device_not_authenticated_without_owner() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;

    send(&mut client, &SignalMessage::ListDevices).await;
    match recv(&mut client).await {
        SignalMessage::Devices { devices } => assert!(devices.is_empty()),
        other => panic!("expected empty devices, got {other:?}"),
    }

    send(
        &mut client,
        &SignalMessage::ConnectDevice {
            device_id: "whatever".to_string(),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Error { message } => assert_eq!(message, "not authenticated"),
        other => panic!("expected error, got {other:?}"),
    }
}

// (u) RenameDevice changes the alias in the returned Devices list;
// ForgetDevice then removes the device from it.
#[tokio::test]
async fn rename_device_updates_alias_and_forget_device_removes_it() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    // D34: linking the device pushes the busy state to the owner.
    recv_devices(&mut client).await;

    send(
        &mut client,
        &SignalMessage::RenameDevice {
            device_id: host_id.clone(),
            alias: Some("Work Mac".to_string()),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Devices { devices } => {
            assert_eq!(devices.len(), 1);
            assert_eq!(devices[0].alias, Some("Work Mac".to_string()));
        }
        other => panic!("expected devices, got {other:?}"),
    }

    send(
        &mut client,
        &SignalMessage::ForgetDevice { device_id: host_id },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Devices { devices } => assert!(devices.is_empty()),
        other => panic!("expected devices, got {other:?}"),
    }
}

// (v) `Bye` for a session_id the server doesn't know -- from a host or from
// a client -- is a silent no-op, not `Error{"not in session"}` (slice 3.5a:
// a stale `Bye` sent after a signaling reconnect, e.g. for a session that
// already ended some other way, shouldn't look like a protocol violation).
#[tokio::test]
async fn bye_for_unknown_session_from_host_or_client_is_a_silent_no_op() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Registered { .. } => {}
        other => panic!("expected registered, got {other:?}"),
    }
    send(
        &mut host,
        &SignalMessage::Bye {
            session_id: "no-such-session".to_string(),
            reason: None,
        },
    )
    .await;
    expect_silence(&mut host, SILENCE_TIMEOUT).await;

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(
        &mut client,
        &SignalMessage::Bye {
            session_id: "no-such-session".to_string(),
            reason: None,
        },
    )
    .await;
    expect_silence(&mut client, SILENCE_TIMEOUT).await;
}

// (w) slice 3.2a (D35): a host reconnecting to signaling while it still has
// a live P2P session (a `session_id` the server itself has no `SessionEntry`
// for -- the same "detached" shape a real signaling-only reconnect leaves
// behind, slice 3.5a) marks the device busy: the linked owner's device list
// shows `busy: true`, a second client can't `ConnectDevice` to it, and only
// the host's own `Bye` for that session frees it again.
#[tokio::test]
async fn host_reconnect_with_live_session_id_marks_device_busy_until_bye() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin, credentials) = match recv(&mut host).await {
        SignalMessage::Registered {
            host_id,
            pin,
            device,
            ..
        } => (
            host_id,
            pin,
            device.expect("first registration issues device credentials"),
        ),
        other => panic!("expected registered, got {other:?}"),
    };

    // Link the device to an owner by joining once via PIN, then end that
    // session normally so the host is free again -- same setup as
    // `connect_device_starts_a_session_for_a_linked_device`.
    let mut owner = connect(&url).await;
    hello(&mut owner, Role::Client).await;
    let (token, _devices) = client_auth_owner(&mut owner, None).await;
    send(&mut owner, &SignalMessage::Join { pin }).await;
    let session_id = match recv(&mut owner).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    send(
        &mut owner,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Bye { .. } => {}
        other => panic!("expected bye, got {other:?}"),
    }
    drop(owner);
    drop(host);

    // The host reconnects to signaling reporting the P2P session it still
    // has live ("s-live") -- this fresh registry entry has no `SessionEntry`
    // for it, same as a real signaling-only reconnect (slice 3.5a) would
    // leave behind before the P2P side later reports back in.
    let mut host2 = connect(&url).await;
    hello(&mut host2, Role::Host).await;
    send(
        &mut host2,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: Some(credentials),
            session_id: Some("s-live".to_string()),
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    match recv(&mut host2).await {
        SignalMessage::Registered {
            host_id: reused_host_id,
            ..
        } => assert_eq!(reused_host_id, host_id),
        other => panic!("expected registered, got {other:?}"),
    }

    let mut viewer = connect(&url).await;
    hello(&mut viewer, Role::Client).await;
    let (_token2, devices) = client_auth_owner(&mut viewer, Some(token.clone())).await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, host_id);
    assert!(devices[0].busy, "device must be busy after re-attaching");

    let mut second_client = connect(&url).await;
    hello(&mut second_client, Role::Client).await;
    client_auth_owner(&mut second_client, Some(token.clone())).await;
    send(
        &mut second_client,
        &SignalMessage::ConnectDevice {
            device_id: host_id.clone(),
        },
    )
    .await;
    match recv(&mut second_client).await {
        SignalMessage::Error { message } => assert_eq!(message, "host busy"),
        other => panic!("expected error, got {other:?}"),
    }

    send(
        &mut host2,
        &SignalMessage::Bye {
            session_id: "s-live".to_string(),
            reason: None,
        },
    )
    .await;
    expect_silence(&mut host2, SILENCE_TIMEOUT).await;

    send(&mut viewer, &SignalMessage::ListDevices).await;
    match recv(&mut viewer).await {
        SignalMessage::Devices { devices } => {
            assert_eq!(devices.len(), 1);
            assert!(
                !devices[0].busy,
                "device must be free again after the host's bye"
            );
        }
        other => panic!("expected devices, got {other:?}"),
    }
}

/// Like `connect`, but presents `X-Real-IP` the way nginx does in production.
async fn connect_as(url: &str, real_ip: &str) -> WsStream {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().expect("build request");
    request
        .headers_mut()
        .insert("x-real-ip", real_ip.parse().expect("header value"));
    let (stream, _response) = timeout(TIMEOUT, connect_async(request))
        .await
        .expect("connect timed out")
        .expect("connect failed");
    stream
}

// Slice 3.6a (D36): wrong-PIN guesses are rate-limited per client IP. After
// 10 misses the IP is blocked even for a correct PIN; another IP is unaffected.
#[tokio::test]
async fn wrong_pin_attempts_are_rate_limited_per_ip() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let pin = match recv(&mut host).await {
        SignalMessage::Registered { pin, .. } => pin,
        other => panic!("expected registered, got {other:?}"),
    };

    let mut attacker = connect_as(&url, "198.51.100.1").await;
    hello(&mut attacker, Role::Client).await;
    for _ in 0..10 {
        send(
            &mut attacker,
            &SignalMessage::Join {
                pin: "000000".to_string(),
            },
        )
        .await;
        match recv(&mut attacker).await {
            SignalMessage::Error { message } => assert_eq!(message, "unknown pin"),
            other => panic!("expected unknown pin, got {other:?}"),
        }
    }
    send(
        &mut attacker,
        &SignalMessage::Join {
            pin: "000000".to_string(),
        },
    )
    .await;
    match recv(&mut attacker).await {
        SignalMessage::Error { message } => assert_eq!(message, "too many attempts"),
        other => panic!("expected too many attempts, got {other:?}"),
    }
    send(&mut attacker, &SignalMessage::Join { pin: pin.clone() }).await;
    match recv(&mut attacker).await {
        SignalMessage::Error { message } => assert_eq!(message, "too many attempts"),
        other => panic!("expected too many attempts, got {other:?}"),
    }

    let mut other = connect_as(&url, "198.51.100.2").await;
    hello(&mut other, Role::Client).await;
    send(&mut other, &SignalMessage::Join { pin }).await;
    match recv(&mut other).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
}

/// Reads one `Browsers` response.
async fn recv_browsers(ws: &mut WsStream) -> Vec<proto::signal::BrowserEntry> {
    match recv(ws).await {
        SignalMessage::Browsers { browsers } => browsers,
        other => panic!("expected browsers, got {other:?}"),
    }
}

/// Asserts the next message is `Error { "not authenticated" }`.
async fn expect_not_authenticated(ws: &mut WsStream) {
    match recv(ws).await {
        SignalMessage::Error { message } => assert_eq!(message, "not authenticated"),
        other => panic!("expected not authenticated, got {other:?}"),
    }
}

// (3.7a-a) a second connection authenticating with the first one's token
// sees the same devices; ListBrowsers shows exactly one browser, current.
#[tokio::test]
async fn second_connection_with_same_token_shares_devices_and_lists_one_browser() {
    let url = spawn_server().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    };

    let mut first = connect(&url).await;
    hello(&mut first, Role::Client).await;
    let (token, _) = client_auth_owner(&mut first, None).await;
    send(&mut first, &SignalMessage::Join { pin }).await;
    match recv(&mut first).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }

    let mut second = connect(&url).await;
    hello(&mut second, Role::Client).await;
    let (token2, devices) = client_auth_owner(&mut second, Some(token.clone())).await;
    assert_eq!(token2, token);
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, host_id);

    send(&mut second, &SignalMessage::ListBrowsers).await;
    let browsers = recv_browsers(&mut second).await;
    assert_eq!(browsers.len(), 1);
    assert!(browsers[0].current);
}

// (3.7a-b) an owner with two tokens: revoking B from A leaves one browser;
// B's connection is then "not authenticated", and B's old token yields a
// brand-new, empty owner. The second token is inserted through the Db
// handle (the wire protocol can't mint one).
#[tokio::test]
async fn revoking_another_browser_signs_that_connection_out() {
    let (url, db) = spawn_server_with_db().await;

    let mut a = connect(&url).await;
    hello(&mut a, Role::Client).await;
    let (token_a, _) = client_auth_owner(&mut a, None).await;
    let (owner_id, token_id_a) = db
        .token_by_hash(&rcdesk_server::devices::hash_secret(&token_a))
        .expect("query token")
        .expect("token a stored");
    db.insert_token(
        &owner_id,
        "token-b-id",
        &rcdesk_server::devices::hash_secret("token-b-secret"),
        "Browser B",
        1,
    )
    .expect("insert second token");

    let mut b = connect(&url).await;
    hello(&mut b, Role::Client).await;
    let (token_b, _) = client_auth_owner(&mut b, Some("token-b-secret".to_string())).await;
    assert_eq!(token_b, "token-b-secret");

    send(&mut a, &SignalMessage::ListBrowsers).await;
    let browsers = recv_browsers(&mut a).await;
    assert_eq!(browsers.len(), 2);
    assert_eq!(browsers.iter().filter(|b| b.current).count(), 1);
    assert!(browsers.iter().any(|b| b.current && b.id == token_id_a));

    send(
        &mut a,
        &SignalMessage::RevokeBrowser {
            id: "token-b-id".to_string(),
        },
    )
    .await;
    let browsers = recv_browsers(&mut a).await;
    assert_eq!(browsers.len(), 1);
    assert_eq!(browsers[0].id, token_id_a);

    send(&mut b, &SignalMessage::ListDevices).await;
    expect_not_authenticated(&mut b).await;

    let mut b2 = connect(&url).await;
    hello(&mut b2, Role::Client).await;
    let (new_token, devices) = client_auth_owner(&mut b2, Some("token-b-secret".to_string())).await;
    assert_ne!(new_token, "token-b-secret");
    assert!(devices.is_empty());
    let (new_owner, _) = db
        .token_by_hash(&rcdesk_server::devices::hash_secret(&new_token))
        .expect("query token")
        .expect("new token stored");
    assert_ne!(new_owner, owner_id);
}

// (3.7a-c) SignOut -> SignedOut; afterwards the connection is anonymous
// (reads answer empty) and the token is no longer recognized.
#[tokio::test]
async fn sign_out_forgets_owner_and_invalidates_token() {
    let url = spawn_server().await;

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    let (token, _) = client_auth_owner(&mut client, None).await;

    send(&mut client, &SignalMessage::SignOut).await;
    match recv(&mut client).await {
        SignalMessage::SignedOut => {}
        other => panic!("expected signed_out, got {other:?}"),
    }
    // Sign-out is a regular exit, not a loss: the connection is anonymous now.
    send(&mut client, &SignalMessage::ListDevices).await;
    match recv(&mut client).await {
        SignalMessage::Devices { devices } => assert!(devices.is_empty()),
        other => panic!("expected empty devices, got {other:?}"),
    }

    let mut again = connect(&url).await;
    hello(&mut again, Role::Client).await;
    let (new_token, _) = client_auth(&mut again, Some(token.clone())).await;
    assert_eq!(new_token, None);
}

// (3.7a-d) RevokeBrowser with the connection's own token id behaves as
// SignOut.
#[tokio::test]
async fn revoking_own_browser_acts_as_sign_out() {
    let url = spawn_server().await;

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;
    send(&mut client, &SignalMessage::ListBrowsers).await;
    let browsers = recv_browsers(&mut client).await;

    send(
        &mut client,
        &SignalMessage::RevokeBrowser {
            id: browsers[0].id.clone(),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::SignedOut => {}
        other => panic!("expected signed_out, got {other:?}"),
    }
    // A regular exit: the connection is anonymous, not "lost".
    send(&mut client, &SignalMessage::ListBrowsers).await;
    assert!(recv_browsers(&mut client).await.is_empty());
}

/// Asserts the next message is `Error { message }` with exactly this text.
async fn expect_error(ws: &mut WsStream, expected: &str) {
    match recv(ws).await {
        SignalMessage::Error { message } => assert_eq!(message, expected),
        other => panic!("expected error {expected:?}, got {other:?}"),
    }
}

// (3.7b-a) U1: ListPasskeys without an owner is empty; the other passkey
// management messages that need an existing owner are "not authenticated".
#[tokio::test]
async fn passkey_management_without_owner_is_empty_or_not_authenticated() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;

    send(&mut client, &SignalMessage::ListPasskeys).await;
    match recv(&mut client).await {
        SignalMessage::Passkeys { passkeys } => assert!(passkeys.is_empty()),
        other => panic!("expected passkeys, got {other:?}"),
    }
    for msg in [
        SignalMessage::PasskeyRegisterFinish {
            credential: "{}".to_string(),
        },
        SignalMessage::DeletePasskey {
            id: "x".to_string(),
        },
    ] {
        send(&mut client, &msg).await;
        expect_not_authenticated(&mut client).await;
    }
}

// (3.7b-b) an authenticated owner with no passkeys gets an empty list, and
// RegisterStart returns options that parse as JSON and demand a resident key.
#[cfg(feature = "passkeys")]
#[tokio::test]
async fn list_passkeys_is_empty_and_register_start_returns_options() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;

    send(&mut client, &SignalMessage::ListPasskeys).await;
    match recv(&mut client).await {
        SignalMessage::Passkeys { passkeys } => assert!(passkeys.is_empty()),
        other => panic!("expected passkeys, got {other:?}"),
    }

    send(&mut client, &SignalMessage::PasskeyRegisterStart).await;
    match recv(&mut client).await {
        SignalMessage::PasskeyRegisterOptions { options } => {
            let json: serde_json::Value = serde_json::from_str(&options).expect("options json");
            assert_eq!(
                json["publicKey"]["authenticatorSelection"]["residentKey"],
                "required"
            );
        }
        other => panic!("expected passkey_register_options, got {other:?}"),
    }
}

// (3.7b-c) Finish without Start, a second Finish and garbage are all
// "passkey failed"; login needs no owner.
#[cfg(feature = "passkeys")]
#[tokio::test]
async fn passkey_finish_without_start_or_with_garbage_fails() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;

    let finish = SignalMessage::PasskeyRegisterFinish {
        credential: "{}".to_string(),
    };
    send(&mut client, &finish).await;
    expect_error(&mut client, "passkey failed").await;

    send(&mut client, &SignalMessage::PasskeyRegisterStart).await;
    let _ = recv(&mut client).await;
    send(&mut client, &finish).await;
    expect_error(&mut client, "passkey failed").await;
    send(&mut client, &finish).await;
    expect_error(&mut client, "passkey failed").await;

    // Login: a stranger connection (no ClientAuth at all).
    let mut stranger = connect(&url).await;
    hello(&mut stranger, Role::Client).await;
    let login_finish = SignalMessage::PasskeyLoginFinish {
        credential: "garbage".to_string(),
    };
    send(&mut stranger, &login_finish).await;
    expect_error(&mut stranger, "passkey failed").await;

    send(&mut stranger, &SignalMessage::PasskeyLoginStart).await;
    match recv(&mut stranger).await {
        SignalMessage::PasskeyLoginOptions { options } => {
            let json: serde_json::Value = serde_json::from_str(&options).expect("options json");
            assert_eq!(json["publicKey"]["userVerification"], "required");
        }
        other => panic!("expected passkey_login_options, got {other:?}"),
    }
    send(&mut stranger, &login_finish).await;
    expect_error(&mut stranger, "passkey failed").await;
    // The state was consumed by the failed finish.
    send(&mut stranger, &login_finish).await;
    expect_error(&mut stranger, "passkey failed").await;
}

// (D47-1) Без фичи `passkeys` список читается из SQLite, а любая церемония
// (старт регистрации и входа) отвечает "passkey failed" (причина --
// "passkeys disabled" -- только в логе).
#[cfg(not(feature = "passkeys"))]
#[tokio::test]
async fn passkey_ceremonies_are_disabled_without_the_feature() {
    let url = spawn_server().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;

    send(&mut client, &SignalMessage::ListPasskeys).await;
    match recv(&mut client).await {
        SignalMessage::Passkeys { passkeys } => assert!(passkeys.is_empty()),
        other => panic!("expected passkeys, got {other:?}"),
    }

    send(&mut client, &SignalMessage::PasskeyRegisterStart).await;
    expect_error(&mut client, "passkey failed").await;

    let mut stranger = connect(&url).await;
    hello(&mut stranger, Role::Client).await;
    send(&mut stranger, &SignalMessage::PasskeyLoginStart).await;
    expect_error(&mut stranger, "passkey failed").await;
}

// (3.7b-d) DeletePasskey removes the owner's own passkey but never someone
// else's. Passkeys are inserted through the Db handle (no authenticator).
#[tokio::test]
async fn delete_passkey_is_scoped_to_the_owner() {
    let (url, db) = spawn_server_with_db().await;
    db.insert_owner("other", 1).expect("other owner");
    db.insert_passkey("foreign", "other", "cred-foreign", "{}", "", 1)
        .expect("foreign passkey");

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    let (token, _) = client_auth_owner(&mut client, None).await;
    let (owner_id, _) = db
        .token_by_hash(&rcdesk_server::devices::hash_secret(&token))
        .expect("token lookup")
        .expect("token present");
    db.insert_passkey("mine", &owner_id, "cred-mine", "{}", "UA", 2)
        .expect("own passkey");

    send(&mut client, &SignalMessage::ListPasskeys).await;
    match recv(&mut client).await {
        SignalMessage::Passkeys { passkeys } => {
            assert_eq!(passkeys.len(), 1);
            assert_eq!(passkeys[0].id, "mine");
        }
        other => panic!("expected passkeys, got {other:?}"),
    }

    send(
        &mut client,
        &SignalMessage::DeletePasskey {
            id: "foreign".to_string(),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Passkeys { passkeys } => assert_eq!(passkeys.len(), 1),
        other => panic!("expected passkeys, got {other:?}"),
    }
    assert_eq!(db.passkeys_for_owner("other").expect("list").len(), 1);

    send(
        &mut client,
        &SignalMessage::DeletePasskey {
            id: "mine".to_string(),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Passkeys { passkeys } => assert!(passkeys.is_empty()),
        other => panic!("expected passkeys, got {other:?}"),
    }
}

/// True once the stream is over (closed, errored, or a Close frame).
async fn stream_ended(ws: &mut WsStream, dur: Duration) -> bool {
    timeout(dur, async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await
    .is_ok()
}

// B1: an oversized frame closes the connection; the server stays alive.
#[tokio::test]
async fn oversized_message_closes_the_connection() {
    let url = spawn_server().await;
    let mut bad = connect(&url).await;
    hello(&mut bad, Role::Client).await;
    let big = serde_json::to_string(&SignalMessage::Join {
        pin: "0".repeat(MAX_MESSAGE_BYTES + 1024),
    })
    .expect("serialize");
    // The server may close while we are still writing; ignore send errors.
    let _ = timeout(TIMEOUT, bad.send(Message::Text(big.into()))).await;
    assert!(
        stream_ended(&mut bad, TIMEOUT).await,
        "connection must be closed after an oversized message"
    );

    let mut good = connect(&url).await;
    hello(&mut good, Role::Client).await;
    send(
        &mut good,
        &SignalMessage::Join {
            pin: "000000".to_string(),
        },
    )
    .await;
    match recv(&mut good).await {
        SignalMessage::Error { message } => assert_eq!(message, "unknown pin"),
        other => panic!("expected error, got {other:?}"),
    }
}

// B1: host name and device alias are cut to 64 chars.
#[tokio::test]
async fn host_name_and_alias_are_truncated_to_64_chars() {
    let url = spawn_server().await;
    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "й".repeat(100),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { host_name, .. } => assert_eq!(host_name.chars().count(), 64),
        other => panic!("expected joined, got {other:?}"),
    }
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    // D34: linking the device pushes the busy state to the owner.
    recv_devices(&mut client).await;

    send(
        &mut client,
        &SignalMessage::RenameDevice {
            device_id: host_id,
            alias: Some("я".repeat(100)),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Devices { devices } => {
            assert_eq!(devices.len(), 1);
            assert_eq!(
                devices[0].alias.as_deref().map(|a| a.chars().count()),
                Some(64)
            );
        }
        other => panic!("expected devices, got {other:?}"),
    }
}

// B1: a peer that stops reading overflows its outbound queue and is
// disconnected; the host is freed for the next client. Multi-threaded
// runtime: the flooding host gets one `not in session` reply per message
// once the client is gone, and its writer must drain them concurrently --
// on the current-thread runtime it starved and the host itself got killed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_that_stops_reading_is_disconnected() {
    // The test floods 600 messages from the host to overflow OUTBOUND_QUEUE
    // (256); the default per-connection message budget (100) would cut the
    // host off first, so raise it here.
    let liveness = Liveness {
        message_burst: 1000,
        ..Default::default()
    };
    let url = spawn_server_with(IceConfig::from_env(), liveness).await;
    let (mut host, mut client, session_id, pin) = host_and_joined_client(&url).await;

    // The client does not read. The host floods it with large ICE candidates.
    for _ in 0..600 {
        let msg = SignalMessage::Ice {
            session_id: session_id.clone(),
            candidate: IceCandidate {
                candidate: "x".repeat(60 * 1024),
                sdp_mid: None,
                sdp_mline_index: None,
            },
        };
        let json = serde_json::to_string(&msg).expect("serialize");
        if timeout(TIMEOUT, host.send(Message::Text(json.into())))
            .await
            .map(|r| r.is_err())
            .unwrap_or(true)
        {
            break;
        }
    }

    // Now the client starts reading and discarding: the stream must end.
    assert!(
        stream_ended(&mut client, Duration::from_secs(15)).await,
        "non-reading client must be disconnected"
    );

    // The host is free again: a second client gets Joined, not "host busy".
    let mut second = connect(&url).await;
    hello(&mut second, Role::Client).await;
    let mut joined = false;
    for _ in 0..20 {
        send(&mut second, &SignalMessage::Join { pin: pin.clone() }).await;
        match recv(&mut second).await {
            SignalMessage::Joined { .. } => {
                joined = true;
                break;
            }
            SignalMessage::Error { message } if message == "host busy" => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(joined, "host must be free after the slow client is dropped");
}

/// Exhausts the per-IP owner-creation budget with `NEW_OWNER_BURST` fresh
/// connections (each becomes an owner lazily). Returns their tokens.
async fn exhaust_owner_limit(url: &str, ip: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for _ in 0..NEW_OWNER_BURST {
        let mut ws = connect_as(url, ip).await;
        hello(&mut ws, Role::Client).await;
        tokens.push(become_owner(&mut ws).await);
    }
    tokens
}

// B2 (audit S-H2), U1: creating new owners is rate-limited per client IP at
// the action that needs an owner; known tokens are free, another IP is
// unaffected.
#[tokio::test]
async fn new_owner_creation_is_rate_limited_per_ip() {
    let url = spawn_server().await;
    let tokens = exhaust_owner_limit(&url, "203.0.113.50").await;

    let mut ws = connect_as(&url, "203.0.113.50").await;
    hello(&mut ws, Role::Client).await;
    send(&mut ws, &SignalMessage::PasskeyRegisterStart).await;
    match recv(&mut ws).await {
        SignalMessage::Error { message } => assert_eq!(message, "too many attempts"),
        other => panic!("expected too many attempts, got {other:?}"),
    }

    let (token, _devices) = client_auth(&mut ws, Some(tokens[0].clone())).await;
    assert_eq!(token, Some(tokens[0].clone()));

    let mut other = connect_as(&url, "203.0.113.51").await;
    hello(&mut other, Role::Client).await;
    become_owner(&mut other).await;
}

// U1: a PIN join with the owner budget exhausted still succeeds, just with
// no owner: nothing linked, session logged with `owner_id = NULL`.
#[tokio::test]
async fn join_with_exhausted_owner_limit_joins_without_an_owner() {
    let (url, db) = spawn_server_with_db().await;
    let ip = "203.0.113.70";
    exhaust_owner_limit(&url, ip).await;
    let owners_before = db.admin_owner_rows().expect("owners").len();
    let (_host, pin) = register_plain_host(&url).await;

    let mut client = connect_as(&url, ip).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    let session_id = match recv(&mut client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };

    expect_silence(&mut client, SILENCE_TIMEOUT).await;
    let rows = db.admin_owner_rows().expect("owners");
    assert_eq!(rows.len(), owners_before);
    assert!(rows.iter().all(|r| r.devices == 0));
    let row = db.session(&session_id).expect("query").expect("row");
    assert_eq!(row.owner_id, None);
}

// U1: an anonymous PIN join lazily creates exactly one owner: the host is
// linked, the session log carries the owner, and the client gets
// `Authenticated` with a token (known to the server) and the device list
// already containing the host.
#[tokio::test]
async fn anonymous_join_creates_one_owner_linked_to_the_host() {
    let (url, db) = spawn_server_with_db().await;
    let (_host, pin) = register_plain_host(&url).await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    let (anon, _) = client_auth(&mut client, None).await;
    assert_eq!(anon, None);

    send(&mut client, &SignalMessage::Join { pin }).await;
    let (session_id, host_device_id) = match recv(&mut client).await {
        SignalMessage::Joined {
            session_id,
            device_id,
            ..
        } => (session_id, device_id.expect("device id")),
        other => panic!("expected joined, got {other:?}"),
    };
    let (token, devices) = expect_authenticated_with_token(&mut client).await;

    let owner = owner_of_token(&db, &token).expect("token is recognized");
    let rows = db.admin_owner_rows().expect("owners");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].owner_id, owner);
    assert_eq!(rows[0].devices, 1);
    assert_eq!(
        db.devices_for_owner(&owner).expect("devices")[0].device_id,
        host_device_id
    );
    assert!(devices.iter().any(|d| d.device_id == host_device_id));
    let row = db.session(&session_id).expect("query").expect("row");
    assert_eq!(row.owner_id, Some(owner));
}

// U1: read requests of an anonymous connection answer empty, never an Error.
#[tokio::test]
async fn anonymous_read_requests_answer_empty() {
    let (url, db) = spawn_server_with_db().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth(&mut client, None).await;

    send(&mut client, &SignalMessage::ListDevices).await;
    match recv(&mut client).await {
        SignalMessage::Devices { devices } => assert!(devices.is_empty()),
        other => panic!("expected devices, got {other:?}"),
    }
    send(&mut client, &SignalMessage::ListPasskeys).await;
    match recv(&mut client).await {
        SignalMessage::Passkeys { passkeys } => assert!(passkeys.is_empty()),
        other => panic!("expected passkeys, got {other:?}"),
    }
    send(&mut client, &SignalMessage::GetAccount).await;
    match recv(&mut client).await {
        SignalMessage::Account { email, is_admin } => {
            assert_eq!(email, None);
            assert!(!is_admin);
        }
        other => panic!("expected account, got {other:?}"),
    }
    send(&mut client, &SignalMessage::ListBrowsers).await;
    match recv(&mut client).await {
        SignalMessage::Browsers { browsers } => assert!(browsers.is_empty()),
        other => panic!("expected browsers, got {other:?}"),
    }
    send(&mut client, &SignalMessage::ListWakeNetworks).await;
    match recv(&mut client).await {
        SignalMessage::WakeNetworks { networks } => assert!(networks.is_empty()),
        other => panic!("expected wake networks, got {other:?}"),
    }
    expect_silence(&mut client, SILENCE_TIMEOUT).await;
    assert!(db.admin_owner_rows().expect("owners").is_empty());
}

// U1: a token revoked mid-connection (the owner existed) is NOT anonymous:
// read requests answer `not authenticated`, which is how the client learns
// about the revocation.
#[tokio::test]
async fn revoked_token_mid_connection_reads_answer_not_authenticated() {
    let (url, db) = spawn_server_with_db().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    let token = become_owner(&mut client).await;
    let owner = owner_of_token(&db, &token).expect("owner");
    let tokens = db.tokens_for_owner(&owner).expect("tokens");
    db.delete_token(&owner, &tokens[0].token_id)
        .expect("revoke");

    for request in [
        SignalMessage::ListDevices,
        SignalMessage::ListPasskeys,
        SignalMessage::GetAccount,
        SignalMessage::ListBrowsers,
        SignalMessage::ListWakeNetworks,
    ] {
        send(&mut client, &request).await;
        expect_not_authenticated(&mut client).await;
    }
}

// U1: actions that need an owner create one lazily and the client learns the
// token: AddRouterWaker (goes on to fail on the unknown network, but the
// owner already exists) and AddManualDevice.
#[tokio::test]
async fn add_router_waker_and_add_manual_device_create_the_owner_lazily() {
    let (url, db) = spawn_server_with_db().await;

    let mut a = connect(&url).await;
    hello(&mut a, Role::Client).await;
    client_auth(&mut a, None).await;
    send(
        &mut a,
        &SignalMessage::AddRouterWaker {
            name: "Router".to_string(),
            network: "192.168.1.0".to_string(),
            prefix: 24,
        },
    )
    .await;
    let (token_a, devices) = expect_authenticated_with_token(&mut a).await;
    assert!(devices.is_empty());
    match recv(&mut a).await {
        SignalMessage::Error { message } => assert_eq!(message, "unknown network"),
        other => panic!("expected unknown network, got {other:?}"),
    }
    assert!(owner_of_token(&db, &token_a).is_some());

    let mut b = connect(&url).await;
    hello(&mut b, Role::Client).await;
    send(
        &mut b,
        &SignalMessage::AddManualDevice {
            name: "PC".to_string(),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            network: "192.168.1.0".to_string(),
            prefix: 24,
        },
    )
    .await;
    let (token_b, _) = expect_authenticated_with_token(&mut b).await;
    match recv(&mut b).await {
        SignalMessage::Error { message } => assert_eq!(message, "unknown network"),
        other => panic!("expected unknown network, got {other:?}"),
    }
    assert!(owner_of_token(&db, &token_b).is_some());
    assert_eq!(db.admin_owner_rows().expect("owners").len(), 2);
}

// U1: PasskeyRegisterStart from an anonymous connection creates the owner and
// sends `Authenticated` with the token before the ceremony options.
#[cfg(feature = "passkeys")]
#[tokio::test]
async fn passkey_register_start_creates_the_owner_lazily() {
    let (url, db) = spawn_server_with_db().await;
    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    client_auth(&mut client, None).await;

    send(&mut client, &SignalMessage::PasskeyRegisterStart).await;
    let (token, _) = expect_authenticated_with_token(&mut client).await;
    match recv(&mut client).await {
        SignalMessage::PasskeyRegisterOptions { .. } => {}
        other => panic!("expected passkey options, got {other:?}"),
    }

    assert!(owner_of_token(&db, &token).is_some());
    assert_eq!(db.admin_owner_rows().expect("owners").len(), 1);
}

/// Registers a host with `device` over a fresh connection from `ip`.
/// Returns the connection and the first response.
async fn register_host_as(
    url: &str,
    ip: &str,
    device: Option<DeviceCredentials>,
) -> (WsStream, SignalMessage) {
    let mut host = connect_as(url, ip).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let response = recv(&mut host).await;
    (host, response)
}

// B2 (audit S-H2): registering new devices is rate-limited per client IP;
// known devices are free, another IP is unaffected.
#[tokio::test]
async fn new_device_registration_is_rate_limited_per_ip() {
    let url = spawn_server().await;
    let ip = "203.0.113.60";

    let mut credentials = None;
    for _ in 0..NEW_DEVICE_BURST {
        let (mut host, response) = register_host_as(&url, ip, None).await;
        match response {
            SignalMessage::Registered { device, .. } => {
                credentials = Some(device.expect("issued credentials"));
            }
            other => panic!("expected registered, got {other:?}"),
        }
        host.close(None).await.expect("close");
    }

    let (mut blocked, response) = register_host_as(&url, ip, None).await;
    match response {
        SignalMessage::Error { message } => assert_eq!(message, "too many attempts"),
        other => panic!("expected too many attempts, got {other:?}"),
    }
    let end = timeout(TIMEOUT, async {
        loop {
            match blocked.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
    assert!(end.is_ok(), "stream must end after the rate-limit error");

    // A known device from the same IP is not limited.
    let (_known, response) = register_host_as(&url, ip, credentials).await;
    match response {
        SignalMessage::Registered { device, .. } => assert!(device.is_none()),
        other => panic!("expected registered, got {other:?}"),
    }

    let (_other, response) = register_host_as(&url, "203.0.113.61", None).await;
    assert!(matches!(response, SignalMessage::Registered { .. }));
}

// B3: TURN credentials are not handed out in `Registered`, only per session.
#[tokio::test]
async fn registered_has_only_stun_but_joined_and_peer_joined_have_turn() {
    let ice = IceConfig::new(
        vec!["stun:stun.example:3478".into()],
        vec!["turn:turn.example:3478".into()],
        "secret".into(),
        3600,
    );
    let url = spawn_server_with(ice, Liveness::default()).await;
    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let pin = match recv(&mut host).await {
        SignalMessage::Registered {
            pin, ice_servers, ..
        } => {
            assert!(!ice_servers.is_empty());
            assert!(ice_servers.iter().all(|s| s.username.is_none()));
            pin
        }
        other => panic!("expected registered, got {other:?}"),
    };

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { ice_servers, .. } => {
            assert!(ice_servers.iter().any(|s| s.username.is_some()));
        }
        other => panic!("expected joined, got {other:?}"),
    }
    match recv(&mut host).await {
        SignalMessage::PeerJoined { ice_servers, .. } => {
            assert!(ice_servers.iter().any(|s| s.username.is_some()));
        }
        other => panic!("expected peer_joined, got {other:?}"),
    }
}

// B3: the server pings an idle connection.
#[tokio::test]
async fn server_pings_idle_connection() {
    let liveness = Liveness {
        ping_interval: Duration::from_millis(100),
        read_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let url = spawn_server_with(IceConfig::from_env(), liveness).await;
    let mut ws = connect(&url).await;
    hello(&mut ws, Role::Client).await;
    let got_ping = timeout(Duration::from_secs(1), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Ping(_))) => return true,
                Some(Ok(_)) => continue,
                _ => return false,
            }
        }
    })
    .await
    .expect("no ping within 1s");
    assert!(got_ping);
}

// B3: a peer that sends nothing (and does not answer pings) is dropped after
// the read timeout; a peer that answers pings stays alive.
#[tokio::test]
async fn silent_peer_is_disconnected_after_read_timeout() {
    let liveness = Liveness {
        ping_interval: Duration::from_millis(100),
        read_timeout: Duration::from_millis(400),
        ..Default::default()
    };
    let url = spawn_server_with(IceConfig::from_env(), liveness).await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Silent".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Registered { .. } => {}
        other => panic!("expected registered, got {other:?}"),
    }
    // Not reading: no automatic Pong goes out.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        stream_ended(&mut host, TIMEOUT).await,
        "silent connection must be closed after the read timeout"
    );

    // Control: a client that keeps reading (and so answers Pings) survives.
    let mut live = connect(&url).await;
    hello(&mut live, Role::Client).await;
    let _ = timeout(Duration::from_secs(1), async {
        loop {
            if live.next().await.is_none() {
                return;
            }
        }
    })
    .await;
    send(
        &mut live,
        &SignalMessage::Join {
            pin: "000000".to_string(),
        },
    )
    .await;
    match recv(&mut live).await {
        SignalMessage::Error { message } => assert_eq!(message, "unknown pin"),
        other => panic!("expected error, got {other:?}"),
    }
}

/// Registers a host (optionally opted into PIN rotation); returns the socket
/// and its first PIN.
async fn register_host_with_rotation(url: &str, pin_rotation: bool) -> (WsStream, String) {
    let mut host = connect(url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let pin = match recv(&mut host).await {
        SignalMessage::Registered { pin, .. } => pin,
        other => panic!("expected registered, got {other:?}"),
    };
    (host, pin)
}

async fn join_expecting_error(url: &str, pin: &str, expected: &str) {
    let mut client = connect(url).await;
    hello(&mut client, Role::Client).await;
    send(
        &mut client,
        &SignalMessage::Join {
            pin: pin.to_string(),
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Error { message } => assert_eq!(message, expected),
        other => panic!("expected error, got {other:?}"),
    }
}

// D44: a host that opted in gets a fresh PIN after every successful join.
#[tokio::test]
async fn join_rotates_pin_for_host_that_opted_in() {
    let url = spawn_server().await;
    let (mut host, old) = register_host_with_rotation(&url, true).await;

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin: old.clone() }).await;
    let session_id = match recv(&mut client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    expect_authenticated_with_token(&mut client).await;
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    let new = match recv(&mut host).await {
        SignalMessage::PinChanged { pin } => pin,
        other => panic!("expected pin_changed, got {other:?}"),
    };
    assert_ne!(new, old);
    assert_eq!(new.len(), 6);

    join_expecting_error(&url, &old, "unknown pin").await;

    send(
        &mut host,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Bye { .. } => {}
        other => panic!("expected bye, got {other:?}"),
    }
    let mut client2 = connect(&url).await;
    hello(&mut client2, Role::Client).await;
    send(&mut client2, &SignalMessage::Join { pin: new }).await;
    match recv(&mut client2).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
}

// D44: an older host (no `pin_rotation`) keeps a static PIN.
#[tokio::test]
async fn join_keeps_pin_static_for_host_without_rotation() {
    let url = spawn_server().await;
    let (mut host, pin) = register_host_with_rotation(&url, false).await;

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin: pin.clone() }).await;
    let session_id = match recv(&mut client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    expect_authenticated_with_token(&mut client).await;
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    expect_silence(&mut host, SILENCE_TIMEOUT).await;

    send(
        &mut host,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    match recv(&mut client).await {
        SignalMessage::Bye { .. } => {}
        other => panic!("expected bye, got {other:?}"),
    }
    let mut client2 = connect(&url).await;
    hello(&mut client2, Role::Client).await;
    send(&mut client2, &SignalMessage::Join { pin }).await;
    match recv(&mut client2).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
}

// S-2: Ping does not extend the hello deadline.
#[tokio::test]
async fn connection_without_hello_is_closed_after_hello_timeout() {
    let liveness = Liveness {
        hello_timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let url = spawn_server_with(IceConfig::from_env(), liveness).await;
    let mut ws = connect(&url).await;
    let closed = timeout(Duration::from_millis(1500), async {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return;
                    }
                }
                item = ws.next() => match item {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    Some(Ok(_)) => {}
                },
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "connection must close despite Pings");
}

// S-2: a host that never registers is dropped after the auth timeout.
#[tokio::test]
async fn host_without_register_is_closed_after_auth_timeout() {
    let liveness = Liveness {
        auth_timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let url = spawn_server_with(IceConfig::from_env(), liveness).await;
    let mut ws = connect(&url).await;
    hello(&mut ws, Role::Host).await;
    let closed = timeout(Duration::from_millis(1500), async {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return;
                    }
                }
                item = ws.next() => match item {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    Some(Ok(_)) => {}
                },
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "host must be closed despite Pings");
}

// S-2: after the first message the auth deadline gives way to the idle timeout.
#[tokio::test]
async fn client_first_message_resets_to_idle_timeout() {
    let liveness = Liveness {
        auth_timeout: Duration::from_millis(300),
        read_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let url = spawn_server_with(IceConfig::from_env(), liveness).await;
    let mut ws = connect(&url).await;
    hello(&mut ws, Role::Client).await;
    client_auth_owner(&mut ws, None).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    send(&mut ws, &SignalMessage::ListDevices).await;
    match recv(&mut ws).await {
        SignalMessage::Devices { .. } => {}
        other => panic!("expected devices, got {other:?}"),
    }
}

// S-2: a message flood on one connection is cut off.
#[tokio::test]
async fn message_flood_closes_connection() {
    let url = spawn_server().await;
    let mut ws = connect(&url).await;
    hello(&mut ws, Role::Client).await;
    for _ in 0..150 {
        send(&mut ws, &SignalMessage::ListDevices).await;
    }
    let mut saw_flood_error = false;
    let ended = timeout(TIMEOUT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(SignalMessage::Error { message }) = serde_json::from_str(&text) {
                        if message == "too many messages" {
                            saw_flood_error = true;
                        }
                    }
                }
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "connection must close after the flood");
    assert!(saw_flood_error, "expected Error{{too many messages}}");
}

// D44: an opted-in host's PIN is rotated by TTL, with `PinChanged`.
#[tokio::test]
async fn pin_expires_after_ttl() {
    // 1 s: the fresh PIN must still be valid by the time the client below
    // joins with it, and `PinChanged` must arrive within `recv`'s 2 s.
    let url = spawn_server_with(
        IceConfig::from_env(),
        Liveness {
            pin_ttl: Duration::from_millis(1000),
            ..Default::default()
        },
    )
    .await;
    let (mut host, old) = register_host_with_rotation(&url, true).await;
    let new = match recv(&mut host).await {
        SignalMessage::PinChanged { pin } => pin,
        other => panic!("expected pin_changed, got {other:?}"),
    };
    assert_ne!(new, old);
    assert_eq!(new.len(), 6);

    join_expecting_error(&url, &old, "unknown pin").await;

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin: new }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
}

#[tokio::test]
async fn pin_ttl_does_not_touch_host_without_rotation() {
    let url = spawn_server_with(
        IceConfig::from_env(),
        Liveness {
            pin_ttl: Duration::from_millis(500),
            ..Default::default()
        },
    )
    .await;
    let (mut host, _pin) = register_host_with_rotation(&url, false).await;
    expect_silence(&mut host, Duration::from_millis(1200)).await;
}

async fn join_and_expect(ws: &mut WsStream, pin: &str, expected: &str) {
    send(
        ws,
        &SignalMessage::Join {
            pin: pin.to_string(),
        },
    )
    .await;
    match recv(ws).await {
        SignalMessage::Error { message } => assert_eq!(message, expected),
        other => panic!("expected {expected}, got {other:?}"),
    }
}

// D2 (audit S-H4): `host busy` confirms a correct PIN, so it spends an attempt.
#[tokio::test]
async fn host_busy_spends_a_pin_attempt() {
    let url = spawn_server().await;
    let (_host, pin) = register_host_with_rotation(&url, false).await;

    let mut a = connect(&url).await;
    hello(&mut a, Role::Client).await;
    send(&mut a, &SignalMessage::Join { pin: pin.clone() }).await;
    match recv(&mut a).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }

    let mut attacker = connect_as(&url, "198.51.100.10").await;
    hello(&mut attacker, Role::Client).await;
    for _ in 0..10 {
        join_and_expect(&mut attacker, &pin, "host busy").await;
    }
    join_and_expect(&mut attacker, &pin, "too many attempts").await;
}

// D2: `already in session` also confirms a correct PIN.
#[tokio::test]
async fn already_in_session_spends_a_pin_attempt() {
    let url = spawn_server().await;
    let (_host1, pin1) = register_host_with_rotation(&url, false).await;
    let (_host2, pin2) = register_host_with_rotation(&url, false).await;

    let mut client = connect_as(&url, "198.51.100.11").await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin: pin1 }).await;
    match recv(&mut client).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
    expect_authenticated_with_token(&mut client).await;
    for _ in 0..10 {
        join_and_expect(&mut client, &pin2, "already in session").await;
    }
    join_and_expect(&mut client, &pin2, "too many attempts").await;
}

// D2: IPv6 clients share one bucket per /64.
#[tokio::test]
async fn ipv6_prefix_shares_the_pin_bucket() {
    let url = spawn_server().await;

    let mut attacker = connect_as(&url, "2001:db8:1:2::1").await;
    hello(&mut attacker, Role::Client).await;
    for _ in 0..10 {
        join_and_expect(&mut attacker, "000000", "unknown pin").await;
    }

    let mut same_prefix = connect_as(&url, "2001:db8:1:2:ffff::9").await;
    hello(&mut same_prefix, Role::Client).await;
    join_and_expect(&mut same_prefix, "000000", "too many attempts").await;

    let mut other_prefix = connect_as(&url, "2001:db8:1:3::1").await;
    hello(&mut other_prefix, Role::Client).await;
    join_and_expect(&mut other_prefix, "000000", "unknown pin").await;
}

// D2: the global bucket stops distributed guessing; it is shared, so even a
// legitimate client with a correct PIN is refused once it is drained.
#[tokio::test]
async fn global_pin_bucket_limits_distributed_guessing() {
    let global = rcdesk_server::ip_limit::GlobalLimiter::new(5, Duration::from_secs(3600));
    let (url, _db) =
        spawn_full_with_global(IceConfig::from_env(), Liveness::default(), global).await;
    let (_host, pin) = register_host_with_rotation(&url, false).await;

    let mut attackers = Vec::new();
    for last in 21..=23 {
        let mut ws = connect_as(&url, &format!("198.51.100.{last}")).await;
        hello(&mut ws, Role::Client).await;
        attackers.push(ws);
    }
    // Attempts 1..=5 spend the global bucket; the 6th (third IP, own limit
    // intact) is refused globally.
    join_and_expect(&mut attackers[0], "000000", "unknown pin").await;
    join_and_expect(&mut attackers[0], "000000", "unknown pin").await;
    join_and_expect(&mut attackers[1], "000000", "unknown pin").await;
    join_and_expect(&mut attackers[1], "000000", "unknown pin").await;
    join_and_expect(&mut attackers[2], "000000", "unknown pin").await;
    join_and_expect(&mut attackers[2], "000000", "too many attempts").await;

    let mut legit = connect_as(&url, "198.51.100.24").await;
    hello(&mut legit, Role::Client).await;
    join_and_expect(&mut legit, &pin, "too many attempts").await;
}

// ---- Slice 3.8a: accounts "email + password" ----

/// Fake mailer recording every `(to, code)` it is asked to send.
#[derive(Clone, Default)]
struct RecordingMailer {
    sent: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// `(old address, new email)` of every email-changed notice.
    changed: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

impl rcdesk_server::mail::Mailer for RecordingMailer {
    fn send_code(
        &self,
        to: &str,
        code: &str,
    ) -> futures_util::future::BoxFuture<'static, anyhow::Result<()>> {
        self.sent
            .lock()
            .expect("mailer mutex")
            .push((to.to_string(), code.to_string()));
        Box::pin(async { Ok(()) })
    }

    fn send_email_changed(
        &self,
        to: &str,
        new_email: &str,
    ) -> futures_util::future::BoxFuture<'static, anyhow::Result<()>> {
        self.changed
            .lock()
            .expect("mailer mutex")
            .push((to.to_string(), new_email.to_string()));
        Box::pin(async { Ok(()) })
    }
}

impl RecordingMailer {
    fn last_code(&self, to: &str) -> String {
        self.sent
            .lock()
            .expect("mailer mutex")
            .iter()
            .rev()
            .find(|(addr, _)| addr == to)
            .map(|(_, code)| code.clone())
            .expect("a code was sent to this address")
    }
}

async fn spawn_with_recording_mailer() -> (String, Db, RecordingMailer) {
    let mailer = RecordingMailer::default();
    let (url, db) = spawn_with_mailer(
        IceConfig::from_env(),
        Liveness::default(),
        rcdesk_server::ip_limit::GlobalLimiter::new(
            rcdesk_server::app::PIN_GLOBAL_BURST,
            rcdesk_server::app::PIN_GLOBAL_REFILL,
        ),
        std::sync::Arc::new(mailer.clone()),
    )
    .await;
    (url, db, mailer)
}

async fn client_conn(url: &str) -> WsStream {
    let mut ws = connect(url).await;
    hello(&mut ws, Role::Client).await;
    ws
}

fn owner_of_token(db: &Db, token: &str) -> Option<String> {
    db.token_by_hash(&rcdesk_server::devices::hash_secret(token))
        .expect("token lookup")
        .map(|(owner, _)| owner)
}

fn link_new_device(db: &Db, owner: &str, device_id: &str) {
    db.insert_device(device_id, "h", device_id, 1)
        .expect("device");
    db.link_device(owner, device_id, 2).expect("link");
}

async fn request_code(ws: &mut WsStream, mailer: &RecordingMailer, email: &str) -> String {
    send(
        ws,
        &SignalMessage::EmailCodeRequest {
            email: email.to_string(),
        },
    )
    .await;
    assert_eq!(recv(ws).await, SignalMessage::EmailCodeSent);
    mailer.last_code(email)
}

async fn confirm(ws: &mut WsStream, email: &str, code: &str, password: &str) {
    confirm_with(ws, email, code, password, None).await;
}

async fn confirm_with(
    ws: &mut WsStream,
    email: &str,
    code: &str,
    password: &str,
    purpose: Option<proto::signal::EmailCodePurpose>,
) {
    send(
        ws,
        &SignalMessage::EmailCodeConfirm {
            email: email.to_string(),
            code: code.to_string(),
            password: password.to_string(),
            purpose,
        },
    )
    .await;
}

/// Sends a hand-written JSON frame (an old client's wire shape).
async fn send_raw_json(ws: &mut WsStream, json: &str) {
    timeout(TIMEOUT, ws.send(Message::Text(json.to_string().into())))
        .await
        .expect("send timed out")
        .expect("send failed");
}

async fn password_login(ws: &mut WsStream, email: &str, password: &str) {
    send(
        ws,
        &SignalMessage::PasswordLogin {
            email: email.to_string(),
            password: password.to_string(),
        },
    )
    .await;
}

/// Reads `Authenticated` + `Account`, returns the token, devices and email.
async fn expect_signed_in(ws: &mut WsStream) -> (String, Vec<proto::signal::DeviceEntry>, String) {
    let (token, devices) = match recv(ws).await {
        SignalMessage::Authenticated {
            token: Some(token),
            devices,
            ..
        } => (token, devices),
        other => panic!("expected authenticated with a token, got {other:?}"),
    };
    let email = match recv(ws).await {
        SignalMessage::Account {
            email: Some(email), ..
        } => email,
        other => panic!("expected account with email, got {other:?}"),
    };
    (token, devices, email)
}

#[tokio::test]
async fn registration_binds_email_to_the_current_owner_and_password_login_finds_it() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let mut a = client_conn(&url).await;
    let (token_a, _) = client_auth_owner(&mut a, None).await;
    let owner = owner_of_token(&db, &token_a).expect("owner");
    link_new_device(&db, &owner, "dev1");

    send(&mut a, &SignalMessage::GetAccount).await;
    assert_eq!(
        recv(&mut a).await,
        SignalMessage::Account {
            email: None,
            is_admin: false
        }
    );

    let code = request_code(&mut a, &mailer, "bob@example.com").await;
    confirm(&mut a, " Bob@Example.com ", &code, "hunter22-pass").await;
    let (token, devices, email) = expect_signed_in(&mut a).await;
    assert_eq!(token, token_a, "registration keeps the connection's token");
    assert_eq!(email, "bob@example.com");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, "dev1");
    assert_eq!(owner_of_token(&db, &token).as_deref(), Some(owner.as_str()));

    send(&mut a, &SignalMessage::GetAccount).await;
    assert_eq!(
        recv(&mut a).await,
        SignalMessage::Account {
            email: Some("bob@example.com".to_string()),
            is_admin: false
        }
    );

    // Another browser signs in with the password and sees the same owner.
    let mut b = client_conn(&url).await;
    password_login(&mut b, "BOB@example.com", "hunter22-pass").await;
    let (token_b, devices_b, email_b) = expect_signed_in(&mut b).await;
    assert_eq!(email_b, "bob@example.com");
    assert_eq!(devices_b.len(), 1);
    assert_eq!(devices_b[0].device_id, "dev1");
    assert_ne!(token_b, token_a);
    assert_eq!(
        owner_of_token(&db, &token_b).as_deref(),
        Some(owner.as_str())
    );
}

#[tokio::test]
async fn password_reset_merges_anonymous_devices_and_revokes_old_sessions() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    // An existing account with a device, one signed-in browser and a password.
    let (account, _token_id, old_token) =
        rcdesk_server::owners::create_owner(&db, "UA", 1).expect("owner");
    link_new_device(&db, &account, "dev-account");
    let old_hash = rcdesk_server::accounts::hash_password("old-password-1").expect("hash");
    assert!(db
        .insert_account(&account, "bob@example.com", &old_hash, 1)
        .expect("account"));

    // An anonymous connection with its own device resets the password.
    let mut anon = client_conn(&url).await;
    let (anon_token, _) = client_auth_owner(&mut anon, None).await;
    let anon_owner = owner_of_token(&db, &anon_token).expect("anon owner");
    link_new_device(&db, &anon_owner, "dev-anon");

    let code = request_code(&mut anon, &mailer, "bob@example.com").await;
    confirm(&mut anon, "bob@example.com", &code, "new-password-2").await;
    let (new_token, devices, email) = expect_signed_in(&mut anon).await;
    assert_eq!(email, "bob@example.com");
    assert_eq!(
        owner_of_token(&db, &new_token).as_deref(),
        Some(account.as_str())
    );
    let mut ids: Vec<_> = devices.iter().map(|d| d.device_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["dev-account", "dev-anon"]);

    // The old browser token no longer works: a fresh anonymous owner appears.
    assert_eq!(owner_of_token(&db, &old_token), None);
    let mut stale = client_conn(&url).await;
    let (fresh_token, fresh_devices) = client_auth_owner(&mut stale, Some(old_token.clone())).await;
    assert_ne!(fresh_token, old_token);
    assert!(fresh_devices.is_empty());

    // Old password is rejected, new one works.
    let mut login = client_conn(&url).await;
    password_login(&mut login, "bob@example.com", "old-password-1").await;
    expect_error(&mut login, "wrong email or password").await;
    password_login(&mut login, "bob@example.com", "new-password-2").await;
    let (_, devices, _) = expect_signed_in(&mut login).await;
    assert_eq!(devices.len(), 2);
}

#[tokio::test]
async fn wrong_password_is_generic_and_ten_failures_lock_the_ip() {
    let (url, db, _mailer) = spawn_with_recording_mailer().await;
    let (account, _, _) = rcdesk_server::owners::create_owner(&db, "UA", 1).expect("owner");
    let hash = rcdesk_server::accounts::hash_password("right-password").expect("hash");
    db.insert_account(&account, "bob@example.com", &hash, 1)
        .expect("account");

    let mut ws = client_conn(&url).await;
    // Unknown address and malformed address give the same answer.
    password_login(&mut ws, "nobody@example.com", "whatever-pass").await;
    expect_error(&mut ws, "wrong email or password").await;
    password_login(&mut ws, "not an email", "whatever-pass").await;
    expect_error(&mut ws, "wrong email or password").await;
    for _ in 0..8 {
        password_login(&mut ws, "bob@example.com", "wrong-password").await;
        expect_error(&mut ws, "wrong email or password").await;
    }
    // Ten failures spent; even the right password is refused now.
    password_login(&mut ws, "bob@example.com", "right-password").await;
    expect_error(&mut ws, "too many attempts").await;
}

#[tokio::test]
async fn successful_logins_do_not_spend_the_login_limit() {
    let (url, db, _mailer) = spawn_with_recording_mailer().await;
    let (account, _, _) = rcdesk_server::owners::create_owner(&db, "UA", 1).expect("owner");
    let hash = rcdesk_server::accounts::hash_password("right-password").expect("hash");
    db.insert_account(&account, "bob@example.com", &hash, 1)
        .expect("account");

    let mut ws = client_conn(&url).await;
    for _ in 0..12 {
        password_login(&mut ws, "bob@example.com", "right-password").await;
        expect_signed_in(&mut ws).await;
    }
}

#[tokio::test]
async fn wrong_code_weak_password_and_invalid_email_are_rejected() {
    let (url, _db, mailer) = spawn_with_recording_mailer().await;
    let mut ws = client_conn(&url).await;
    client_auth_owner(&mut ws, None).await;

    send(
        &mut ws,
        &SignalMessage::EmailCodeRequest {
            email: "nope".to_string(),
        },
    )
    .await;
    expect_error(&mut ws, "invalid email").await;
    confirm(&mut ws, "nope", "123456", "long-enough-pass").await;
    expect_error(&mut ws, "invalid email").await;

    let code = request_code(&mut ws, &mailer, "bob@example.com").await;
    let wrong = if code == "000000" { "111111" } else { "000000" };
    confirm(&mut ws, "bob@example.com", wrong, "long-enough-pass").await;
    expect_error(&mut ws, "wrong code").await;

    // A weak password does not burn a code attempt: the real code still works.
    confirm(&mut ws, "bob@example.com", &code, "short").await;
    expect_error(&mut ws, "weak password").await;
    confirm(&mut ws, "bob@example.com", &code, "long-enough-pass").await;
    expect_signed_in(&mut ws).await;
}

#[tokio::test]
async fn second_code_request_within_a_minute_is_refused() {
    let (url, _db, mailer) = spawn_with_recording_mailer().await;
    let mut ws = client_conn(&url).await;
    request_code(&mut ws, &mailer, "bob@example.com").await;
    send(
        &mut ws,
        &SignalMessage::EmailCodeRequest {
            email: "bob@example.com".to_string(),
        },
    )
    .await;
    expect_error(&mut ws, "too many attempts").await;
}

#[tokio::test]
async fn disabled_mailer_reports_email_unavailable() {
    let url = spawn_server().await;
    let mut ws = client_conn(&url).await;
    client_auth_owner(&mut ws, None).await;
    send(
        &mut ws,
        &SignalMessage::EmailCodeRequest {
            email: "bob@example.com".to_string(),
        },
    )
    .await;
    expect_error(&mut ws, "email unavailable").await;
}

#[tokio::test]
async fn owner_with_an_account_cannot_register_another_email() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let mut ws = client_conn(&url).await;
    let (token, _) = client_auth_owner(&mut ws, None).await;
    let owner = owner_of_token(&db, &token).expect("owner");
    let hash = rcdesk_server::accounts::hash_password("right-password").expect("hash");
    db.insert_account(&owner, "bob@example.com", &hash, 1)
        .expect("account");

    let code = request_code(&mut ws, &mailer, "other@example.com").await;
    confirm(&mut ws, "other@example.com", &code, "long-enough-pass").await;
    expect_error(&mut ws, "already registered").await;
}

// U1: GetAccount without an owner is an empty account; registering by email
// without an owner creates one lazily (an early `Authenticated` with the new
// token, then the usual `Authenticated` + `Account`).
#[tokio::test]
async fn registration_without_an_owner_creates_one_lazily_and_get_account_is_empty() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let mut ws = client_conn(&url).await;
    send(&mut ws, &SignalMessage::GetAccount).await;
    match recv(&mut ws).await {
        SignalMessage::Account { email, is_admin } => {
            assert_eq!(email, None);
            assert!(!is_admin);
        }
        other => panic!("expected account, got {other:?}"),
    }
    assert!(db.admin_owner_rows().expect("owners").is_empty());
    let code = request_code(&mut ws, &mailer, "bob@example.com").await;
    confirm(&mut ws, "bob@example.com", &code, "long-enough-pass").await;
    let (early_token, _) = expect_authenticated_with_token(&mut ws).await;
    let (token, _devices, email) = expect_signed_in(&mut ws).await;
    assert_eq!(token, early_token);
    assert_eq!(email, "bob@example.com");
    assert_eq!(db.admin_owner_rows().expect("owners").len(), 1);
}

// ---- EmailCodeConfirm purpose ----

#[tokio::test]
async fn reset_purpose_without_an_account_is_refused_and_creates_nothing() {
    use proto::signal::EmailCodePurpose;
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let mut ws = client_conn(&url).await;
    let (token, _) = client_auth_owner(&mut ws, None).await;
    let owner = owner_of_token(&db, &token).expect("owner");

    let code = request_code(&mut ws, &mailer, "ghost@example.com").await;
    confirm_with(
        &mut ws,
        "ghost@example.com",
        &code,
        "long-enough-pass",
        Some(EmailCodePurpose::Reset),
    )
    .await;
    expect_error(&mut ws, "no such account").await;
    assert!(db
        .account_by_email("ghost@example.com")
        .expect("lookup")
        .is_none());
    assert_eq!(db.email_for_owner(&owner).expect("email"), None);
}

#[tokio::test]
async fn register_purpose_with_a_taken_email_is_refused_and_keeps_the_other_password() {
    use proto::signal::EmailCodePurpose;
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let (other_owner, _, _) = rcdesk_server::owners::create_owner(&db, "UA", 1).expect("owner");
    let other_hash = rcdesk_server::accounts::hash_password("old-password-1").expect("hash");
    assert!(db
        .insert_account(&other_owner, "bob@example.com", &other_hash, 1)
        .expect("account"));

    let mut ws = client_conn(&url).await;
    let (token, _) = client_auth_owner(&mut ws, None).await;
    let owner = owner_of_token(&db, &token).expect("owner");
    let code = request_code(&mut ws, &mailer, "bob@example.com").await;
    confirm_with(
        &mut ws,
        "bob@example.com",
        &code,
        "new-password-2",
        Some(EmailCodePurpose::Register),
    )
    .await;
    expect_error(&mut ws, "email taken").await;
    assert_eq!(db.email_for_owner(&owner).expect("email"), None);

    // The other account's password is untouched and the new one does not work.
    let mut login = client_conn(&url).await;
    password_login(&mut login, "bob@example.com", "new-password-2").await;
    expect_error(&mut login, "wrong email or password").await;
    password_login(&mut login, "bob@example.com", "old-password-1").await;
    let (_, _, email) = expect_signed_in(&mut login).await;
    assert_eq!(email, "bob@example.com");
}

#[tokio::test]
async fn explicit_register_purpose_registers_on_a_free_email() {
    use proto::signal::EmailCodePurpose;
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let mut ws = client_conn(&url).await;
    let (token, _) = client_auth_owner(&mut ws, None).await;
    let owner = owner_of_token(&db, &token).expect("owner");
    let code = request_code(&mut ws, &mailer, "bob@example.com").await;
    confirm_with(
        &mut ws,
        "bob@example.com",
        &code,
        "hunter22-pass",
        Some(EmailCodePurpose::Register),
    )
    .await;
    let (_, _, email) = expect_signed_in(&mut ws).await;
    assert_eq!(email, "bob@example.com");
    assert_eq!(
        db.email_for_owner(&owner).expect("email").as_deref(),
        Some("bob@example.com")
    );
}

#[tokio::test]
async fn explicit_reset_purpose_resets_an_existing_account() {
    use proto::signal::EmailCodePurpose;
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let (acc, _, _) = rcdesk_server::owners::create_owner(&db, "UA", 1).expect("owner");
    let hash = rcdesk_server::accounts::hash_password("old-password-1").expect("hash");
    assert!(db
        .insert_account(&acc, "carol@example.com", &hash, 1)
        .expect("account"));
    let mut ws = client_conn(&url).await;
    client_auth_owner(&mut ws, None).await;
    let code = request_code(&mut ws, &mailer, "carol@example.com").await;
    confirm_with(
        &mut ws,
        "carol@example.com",
        &code,
        "new-password-2",
        Some(EmailCodePurpose::Reset),
    )
    .await;
    let (_, _, email) = expect_signed_in(&mut ws).await;
    assert_eq!(email, "carol@example.com");
    let mut login = client_conn(&url).await;
    password_login(&mut login, "carol@example.com", "new-password-2").await;
    expect_signed_in(&mut login).await;
}

#[tokio::test]
async fn old_client_without_purpose_still_resets_by_existing_email() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let (acc, _, _) = rcdesk_server::owners::create_owner(&db, "UA", 1).expect("owner");
    let hash = rcdesk_server::accounts::hash_password("old-password-1").expect("hash");
    assert!(db
        .insert_account(&acc, "dave@example.com", &hash, 1)
        .expect("account"));
    let mut ws = client_conn(&url).await;
    client_auth_owner(&mut ws, None).await;
    let code = request_code(&mut ws, &mailer, "dave@example.com").await;
    send_raw_json(
        &mut ws,
        &format!(
            r#"{{"type":"email_code_confirm","email":"dave@example.com","code":"{code}","password":"new-password-2"}}"#
        ),
    )
    .await;
    let (_, _, email) = expect_signed_in(&mut ws).await;
    assert_eq!(email, "dave@example.com");
    let mut login = client_conn(&url).await;
    password_login(&mut login, "dave@example.com", "new-password-2").await;
    expect_signed_in(&mut login).await;
}

// ---- Email change for a signed-in account ----

async fn email_change(ws: &mut WsStream, email: &str, code: &str, password: &str) {
    send(
        ws,
        &SignalMessage::EmailChange {
            email: email.to_string(),
            code: code.to_string(),
            password: password.to_string(),
        },
    )
    .await;
}

/// Registers `email` / `password` on a fresh connection; returns the
/// connection and its owner.
async fn registered_conn(
    url: &str,
    db: &Db,
    mailer: &RecordingMailer,
    email: &str,
    password: &str,
) -> (WsStream, String) {
    let mut ws = client_conn(url).await;
    let (token, _) = client_auth_owner(&mut ws, None).await;
    let owner = owner_of_token(db, &token).expect("owner");
    let code = request_code(&mut ws, mailer, email).await;
    confirm(&mut ws, email, &code, password).await;
    expect_signed_in(&mut ws).await;
    (ws, owner)
}

#[tokio::test]
async fn email_change_moves_the_account_and_notifies_the_old_address() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let (mut ws, owner) =
        registered_conn(&url, &db, &mailer, "old@example.com", "hunter22-pass").await;

    let code = request_code(&mut ws, &mailer, "new@example.com").await;
    email_change(&mut ws, " New@Example.com ", &code, "hunter22-pass").await;
    assert_eq!(
        recv(&mut ws).await,
        SignalMessage::Account {
            email: Some("new@example.com".to_string()),
            is_admin: false
        }
    );
    assert_eq!(
        db.email_for_owner(&owner).expect("email").as_deref(),
        Some("new@example.com")
    );
    // The notice goes out right after the reply; give the server a moment.
    for _ in 0..50 {
        if !mailer.changed.lock().expect("mailer mutex").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        *mailer.changed.lock().expect("mailer mutex"),
        vec![("old@example.com".to_string(), "new@example.com".to_string())]
    );

    // The old address no longer logs in; the new one does with the same password.
    let mut login = client_conn(&url).await;
    password_login(&mut login, "old@example.com", "hunter22-pass").await;
    expect_error(&mut login, "wrong email or password").await;
    password_login(&mut login, "new@example.com", "hunter22-pass").await;
    let (_, _, email) = expect_signed_in(&mut login).await;
    assert_eq!(email, "new@example.com");
}

#[tokio::test]
async fn email_change_with_wrong_password_keeps_the_code_valid() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let (mut ws, owner) =
        registered_conn(&url, &db, &mailer, "old@example.com", "hunter22-pass").await;

    let code = request_code(&mut ws, &mailer, "new@example.com").await;
    email_change(&mut ws, "new@example.com", &code, "not-the-password").await;
    expect_error(&mut ws, "wrong password").await;
    assert_eq!(
        db.email_for_owner(&owner).expect("email").as_deref(),
        Some("old@example.com")
    );

    email_change(&mut ws, "new@example.com", &code, "hunter22-pass").await;
    assert_eq!(
        recv(&mut ws).await,
        SignalMessage::Account {
            email: Some("new@example.com".to_string()),
            is_admin: false
        }
    );
}

#[tokio::test]
async fn email_change_with_wrong_code_is_rejected() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let (mut ws, owner) =
        registered_conn(&url, &db, &mailer, "old@example.com", "hunter22-pass").await;

    let code = request_code(&mut ws, &mailer, "new@example.com").await;
    let wrong = if code == "000000" { "111111" } else { "000000" };
    email_change(&mut ws, "new@example.com", wrong, "hunter22-pass").await;
    expect_error(&mut ws, "wrong code").await;
    assert_eq!(
        db.email_for_owner(&owner).expect("email").as_deref(),
        Some("old@example.com")
    );
    assert!(mailer.changed.lock().expect("mailer mutex").is_empty());
}

#[tokio::test]
async fn email_change_to_a_taken_email_is_rejected() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    // Another account is set up directly: the per-IP code limiter is small.
    let (other_owner, _, _) = rcdesk_server::owners::create_owner(&db, "UA", 1).expect("owner");
    let other_hash = rcdesk_server::accounts::hash_password("other-pass-1").expect("hash");
    assert!(db
        .insert_account(&other_owner, "taken@example.com", &other_hash, 1)
        .expect("account"));
    let (mut ws, owner) =
        registered_conn(&url, &db, &mailer, "old@example.com", "hunter22-pass").await;

    let code = request_code(&mut ws, &mailer, "taken@example.com").await;
    email_change(&mut ws, "taken@example.com", &code, "hunter22-pass").await;
    expect_error(&mut ws, "email taken").await;
    assert_eq!(
        db.email_for_owner(&owner).expect("email").as_deref(),
        Some("old@example.com")
    );
    assert_eq!(
        db.email_for_owner(&other_owner).expect("email").as_deref(),
        Some("taken@example.com")
    );
}

#[tokio::test]
async fn email_change_to_the_current_email_is_rejected() {
    let (url, db, mailer) = spawn_with_recording_mailer().await;
    let (mut ws, _owner) =
        registered_conn(&url, &db, &mailer, "old@example.com", "hunter22-pass").await;

    email_change(&mut ws, "OLD@example.com", "123456", "hunter22-pass").await;
    expect_error(&mut ws, "same email").await;
}

#[tokio::test]
async fn email_change_requires_an_account_and_an_owner() {
    let (url, _db, _mailer) = spawn_with_recording_mailer().await;

    // Owner without an account.
    let mut ws = client_conn(&url).await;
    client_auth_owner(&mut ws, None).await;
    email_change(&mut ws, "new@example.com", "123456", "hunter22-pass").await;
    expect_error(&mut ws, "no account").await;

    // Connection without an owner.
    let mut anon = client_conn(&url).await;
    email_change(&mut anon, "new@example.com", "123456", "hunter22-pass").await;
    expect_error(&mut anon, "not authenticated").await;

    // Invalid new address.
    email_change(&mut anon, "nope", "123456", "hunter22-pass").await;
    expect_error(&mut anon, "invalid email").await;
}

// Журнал сеансов: Join по PIN создаёт строку (via='pin'), SessionStats хоста
// пишет байты, Bye клиента закрывает сеанс.
#[tokio::test]
async fn session_log_records_join_stats_and_bye() {
    let (url, db) = spawn_server_with_db().await;

    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    };
    assert_eq!(
        db.host_version(&host_id).expect("query").as_deref(),
        Some("0.1.0")
    );

    let mut client = connect(&url).await;
    hello(&mut client, Role::Client).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    let session_id = match recv(&mut client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    let (join_token, _) = expect_authenticated_with_token(&mut client).await;
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }

    let row = db.session(&session_id).expect("query").expect("row");
    assert_eq!(row.via, "pin");
    assert_eq!(row.device_id, host_id);
    // The anonymous joiner became an owner lazily; the log row points at it.
    assert_eq!(row.owner_id, owner_of_token(&db, &join_token));
    assert!(row.owner_id.is_some());
    assert_eq!(row.ended_at, None);

    send(
        &mut host,
        &SignalMessage::SessionStats {
            session_id: session_id.clone(),
            bytes_sent: 1000,
            bytes_received: 2000,
            relay: true,
            final_report: false,
        },
    )
    .await;
    // Сервер ничего не отвечает; ждём применения статистики опросом БД.
    let mut applied = false;
    for _ in 0..40 {
        let row = db.session(&session_id).expect("query").expect("row");
        if row.bytes_sent == 1000 {
            assert_eq!(row.bytes_received, 2000);
            assert!(row.relay);
            applied = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(applied, "session stats were not recorded");

    send(
        &mut client,
        &SignalMessage::Bye {
            session_id: session_id.clone(),
            reason: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Bye { .. } => {}
        other => panic!("expected bye, got {other:?}"),
    }
    let row = db.session(&session_id).expect("query").expect("row");
    assert!(row.ended_at.is_some());
    assert_eq!(row.end_reason.as_deref(), Some("client_bye"));
}

// ---- Admin cabinet (A3) ----

async fn spawn_with_admin_list(admins: &[&str]) -> (String, Db, RecordingMailer) {
    let mailer = RecordingMailer::default();
    let (url, db) = spawn_with_admins(
        IceConfig::from_env(),
        Liveness::default(),
        rcdesk_server::ip_limit::GlobalLimiter::new(
            rcdesk_server::app::PIN_GLOBAL_BURST,
            rcdesk_server::app::PIN_GLOBAL_REFILL,
        ),
        std::sync::Arc::new(mailer.clone()),
        rcdesk_server::admin::parse_admin_emails(&admins.join(",")),
    )
    .await;
    (url, db, mailer)
}

async fn expect_forbidden(ws: &mut WsStream) {
    assert_eq!(
        recv(ws).await,
        SignalMessage::Error {
            message: "forbidden".to_string()
        }
    );
}

#[tokio::test]
async fn admin_gets_snapshot_and_sets_note_while_others_are_forbidden() {
    let (url, db, mailer) = spawn_with_admin_list(&[" Boss@Example.com "]).await;

    // Анонимный владелец: не админ.
    let mut anon = client_conn(&url).await;
    let (anon_token, _) = client_auth_owner(&mut anon, None).await;
    let anon_owner = owner_of_token(&db, &anon_token).expect("owner");
    send(&mut anon, &SignalMessage::GetAccount).await;
    assert_eq!(
        recv(&mut anon).await,
        SignalMessage::Account {
            email: None,
            is_admin: false
        }
    );
    send(&mut anon, &SignalMessage::AdminGet).await;
    expect_forbidden(&mut anon).await;
    send(
        &mut anon,
        &SignalMessage::AdminSetNote {
            owner_id: anon_owner.clone(),
            note: Some("x".to_string()),
        },
    )
    .await;
    expect_forbidden(&mut anon).await;
    assert_eq!(db.admin_owner_rows().unwrap()[0].note, None);

    // Обычный пользователь с почтой: не админ.
    let (mut user, _) =
        registered_conn(&url, &db, &mailer, "user@example.com", "hunter22-pass").await;
    send(&mut user, &SignalMessage::AdminGet).await;
    expect_forbidden(&mut user).await;

    // Админ: Account.is_admin == true, AdminData, заметка.
    let mut admin = client_conn(&url).await;
    let (admin_token, _) = client_auth_owner(&mut admin, None).await;
    let admin_owner = owner_of_token(&db, &admin_token).expect("owner");
    link_new_device(&db, &admin_owner, "dev-admin");
    let code = request_code(&mut admin, &mailer, "boss@example.com").await;
    confirm(&mut admin, "boss@example.com", &code, "hunter22-pass").await;
    let (_, _, email) = expect_signed_in_admin(&mut admin).await;
    assert_eq!(email, "boss@example.com");

    send(&mut admin, &SignalMessage::AdminGet).await;
    let data = match recv(&mut admin).await {
        SignalMessage::AdminData { data } => data,
        other => panic!("expected admin data, got {other:?}"),
    };
    assert_eq!(data.summary.users_total, 3);
    assert_eq!(data.summary.users_with_email, 2);
    assert_eq!(data.summary.devices_total, 1);
    assert_eq!(data.daily.len(), 30);
    assert!(data.users.iter().any(|u| u.owner_id == anon_owner));

    let long = "я".repeat(250);
    send(
        &mut admin,
        &SignalMessage::AdminSetNote {
            owner_id: anon_owner.clone(),
            note: Some(format!("  {long}  ")),
        },
    )
    .await;
    let data = match recv(&mut admin).await {
        SignalMessage::AdminData { data } => data,
        other => panic!("expected admin data, got {other:?}"),
    };
    let user = data
        .users
        .iter()
        .find(|u| u.owner_id == anon_owner)
        .expect("user");
    assert_eq!(user.note.as_deref().map(|n| n.chars().count()), Some(200));

    send(
        &mut admin,
        &SignalMessage::AdminSetNote {
            owner_id: anon_owner.clone(),
            note: Some("   ".to_string()),
        },
    )
    .await;
    let data = match recv(&mut admin).await {
        SignalMessage::AdminData { data } => data,
        other => panic!("expected admin data, got {other:?}"),
    };
    assert_eq!(
        data.users
            .iter()
            .find(|u| u.owner_id == anon_owner)
            .expect("user")
            .note,
        None
    );
}

/// `expect_signed_in` для админа: `Account.is_admin` обязан быть `true`.
async fn expect_signed_in_admin(
    ws: &mut WsStream,
) -> (String, Vec<proto::signal::DeviceEntry>, String) {
    let token = match recv(ws).await {
        SignalMessage::Authenticated {
            token: Some(token), ..
        } => token,
        other => panic!("expected authenticated with a token, got {other:?}"),
    };
    match recv(ws).await {
        SignalMessage::Account {
            email: Some(email),
            is_admin,
        } => {
            assert!(is_admin, "admin email must yield is_admin");
            (token, Vec::new(), email)
        }
        other => panic!("expected account with email, got {other:?}"),
    }
}

#[tokio::test]
async fn admin_is_empty_without_configured_admins() {
    let (url, db, mailer) = spawn_with_admin_list(&[]).await;
    let (mut ws, _) =
        registered_conn(&url, &db, &mailer, "boss@example.com", "hunter22-pass").await;
    send(&mut ws, &SignalMessage::GetAccount).await;
    assert_eq!(
        recv(&mut ws).await,
        SignalMessage::Account {
            email: Some("boss@example.com".to_string()),
            is_admin: false
        }
    );
    send(&mut ws, &SignalMessage::AdminGet).await;
    expect_forbidden(&mut ws).await;
}

#[tokio::test]
async fn admin_get_without_authentication_is_not_authenticated() {
    let (url, _db, _mailer) = spawn_with_admin_list(&["boss@example.com"]).await;
    let mut ws = client_conn(&url).await;
    send(&mut ws, &SignalMessage::AdminGet).await;
    expect_not_authenticated(&mut ws).await;
}

/// D34: reads the next message and expects a pushed `Devices` list.
async fn recv_devices(ws: &mut WsStream) -> Vec<proto::signal::DeviceEntry> {
    match recv(ws).await {
        SignalMessage::Devices { devices } => devices,
        other => panic!("expected devices, got {other:?}"),
    }
}

/// D34: registers a host, links it to a fresh owner by one PIN join + Bye and
/// leaves the owner's client connected (authenticated) afterwards.
/// Returns `(host, host_id, credentials, owner_client, owner_token)`.
async fn host_linked_to_connected_owner(
    url: &str,
) -> (WsStream, String, DeviceCredentials, WsStream, String) {
    let mut host = connect(url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin, creds) = match recv(&mut host).await {
        SignalMessage::Registered {
            host_id,
            pin,
            device: Some(device),
            ..
        } => (host_id, pin, device),
        other => panic!("expected registered, got {other:?}"),
    };
    let mut client = connect(url).await;
    hello(&mut client, Role::Client).await;
    let (token, _) = client_auth_owner(&mut client, None).await;
    send(&mut client, &SignalMessage::Join { pin }).await;
    let session_id = match recv(&mut client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    // Link happens after Joined; its busy push follows.
    let devices = recv_devices(&mut client).await;
    assert!(devices[0].busy);
    assert!(matches!(
        recv(&mut host).await,
        SignalMessage::PeerJoined { .. }
    ));
    send(
        &mut client,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    assert!(matches!(recv(&mut host).await, SignalMessage::Bye { .. }));
    let devices = recv_devices(&mut client).await;
    assert!(devices[0].online && !devices[0].busy);
    (host, host_id, creds, client, token)
}

// D34: presence changes are pushed as `Devices` to the owner's connected
// clients without `list_devices`; another owner's client hears nothing.
#[tokio::test]
async fn presence_changes_are_pushed_to_the_owner_but_not_to_others() {
    let url = spawn_server().await;
    let (host, host_id, creds, mut owner, _token) = host_linked_to_connected_owner(&url).await;

    let mut stranger = connect(&url).await;
    hello(&mut stranger, Role::Client).await;
    client_auth_owner(&mut stranger, None).await;

    drop(host);
    let devices = recv_devices(&mut owner).await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, host_id);
    assert!(!devices[0].online);

    let (_host, response) = register_host_as(&url, "127.0.0.1", Some(creds)).await;
    assert!(matches!(response, SignalMessage::Registered { .. }));
    let devices = recv_devices(&mut owner).await;
    assert!(devices[0].online && !devices[0].busy);

    expect_silence(&mut stranger, SILENCE_TIMEOUT).await;
}

// D34: a ConnectDevice session and the client's disconnect flip `busy`
// for the owner's other open connection.
#[tokio::test]
async fn session_busy_state_is_pushed_to_other_owner_connections() {
    let url = spawn_server().await;
    let (_host, host_id, _creds, mut owner, token) = host_linked_to_connected_owner(&url).await;
    let mut watcher = connect(&url).await;
    hello(&mut watcher, Role::Client).await;
    client_auth_owner(&mut watcher, Some(token)).await;

    send(
        &mut owner,
        &SignalMessage::ConnectDevice {
            device_id: host_id.clone(),
        },
    )
    .await;
    assert!(matches!(
        recv(&mut owner).await,
        SignalMessage::Joined { .. }
    ));
    let devices = recv_devices(&mut watcher).await;
    assert_eq!(devices[0].device_id, host_id);
    assert!(devices[0].busy);

    drop(owner);
    let devices = recv_devices(&mut watcher).await;
    assert!(devices[0].online && !devices[0].busy);
}

// ---------------------------------------------------------------------
// Слайс W: Wake-on-LAN
// ---------------------------------------------------------------------

fn nic(mac: &str, ip: &str, prefix: u8) -> proto::signal::NetIface {
    proto::signal::NetIface {
        mac: mac.to_string(),
        ipv4: ip.to_string(),
        prefix,
    }
}

/// Регистрирует хост с картами `ifaces` и привязывает к владельцу `client`
/// (PIN-вход + Bye). Возвращает (хост, device_id, учётные данные).
async fn wake_host(
    url: &str,
    client: &mut WsStream,
    device: Option<DeviceCredentials>,
    ifaces: Vec<proto::signal::NetIface>,
) -> (WsStream, String, DeviceCredentials) {
    let mut host = connect(url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Wake Host".to_string(),
            device,
            session_id: None,
            pin_rotation: false,
            ifaces,
            os: None,
        },
    )
    .await;
    let (host_id, pin, creds) = match recv(&mut host).await {
        SignalMessage::Registered {
            host_id,
            pin,
            device,
            ..
        } => (host_id, pin, device),
        other => panic!("expected registered, got {other:?}"),
    };
    send(client, &SignalMessage::Join { pin }).await;
    let session_id = match recv(client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    wait_devices(client, |d| {
        d.iter().any(|e| e.device_id == host_id && e.busy)
    })
    .await;
    assert!(matches!(
        recv(&mut host).await,
        SignalMessage::PeerJoined { .. }
    ));
    send(
        client,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    assert!(matches!(recv(&mut host).await, SignalMessage::Bye { .. }));
    wait_devices(client, |d| {
        d.iter()
            .any(|e| e.device_id == host_id && e.online && !e.busy)
    })
    .await;
    (
        host,
        host_id.clone(),
        creds.unwrap_or(DeviceCredentials {
            device_id: host_id,
            secret: String::new(),
        }),
    )
}

/// Читает пуши `Devices`, пока список не удовлетворит `pred`.
async fn wait_devices(
    ws: &mut WsStream,
    pred: impl Fn(&[proto::signal::DeviceEntry]) -> bool,
) -> Vec<proto::signal::DeviceEntry> {
    for _ in 0..10 {
        let devices = recv_devices(ws).await;
        if pred(&devices) {
            return devices;
        }
    }
    panic!("expected devices state never arrived");
}

async fn wake_owner(url: &str) -> WsStream {
    let mut client = connect(url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;
    client
}

fn entry<'a>(
    devices: &'a [proto::signal::DeviceEntry],
    id: &str,
) -> &'a proto::signal::DeviceEntry {
    devices.iter().find(|d| d.device_id == id).expect("device")
}

#[tokio::test]
async fn wake_device_sends_command_to_waker_in_same_subnet() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (mut waker, waker_id, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("AA:00:00:00:00:01", "192.168.1.10", 24)],
    )
    .await;
    let (target, target_id, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:02", "192.168.1.20", 24)],
    )
    .await;
    drop(target);
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == target_id && !e.online)
    })
    .await;
    assert!(entry(&devices, &target_id).can_wake);
    assert!(!entry(&devices, &waker_id).can_wake);

    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: target_id.clone(),
        },
    )
    .await;
    match recv(&mut waker).await {
        SignalMessage::SendWake { targets } => assert_eq!(
            targets,
            vec![proto::signal::WakeTarget {
                mac: "aa:00:00:00:00:02".to_string(),
                broadcast: "192.168.1.255".to_string(),
            }]
        ),
        other => panic!("expected send_wake, got {other:?}"),
    }
    assert_eq!(
        recv(&mut owner).await,
        SignalMessage::WakeSent {
            device_id: target_id.clone(),
            wakers: 1
        }
    );

    // Повтор в течение 10 с отклоняется.
    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: target_id,
        },
    )
    .await;
    expect_error(&mut owner, "too many attempts").await;
}

#[tokio::test]
async fn wake_waker_in_other_subnet_is_not_a_waker() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (_waker, _, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.2.10", 24)],
    )
    .await;
    let (target, target_id, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:02", "192.168.1.20", 24)],
    )
    .await;
    drop(target);
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == target_id && !e.online)
    })
    .await;
    assert!(!entry(&devices, &target_id).can_wake);

    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: target_id,
        },
    )
    .await;
    expect_error(&mut owner, "no waker online").await;
}

#[tokio::test]
async fn wake_host_of_other_owner_is_not_a_waker() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let mut stranger = wake_owner(&url).await;
    let (mut foreign, _, _) = wake_host(
        &url,
        &mut stranger,
        None,
        vec![nic("aa:00:00:00:00:09", "192.168.1.30", 24)],
    )
    .await;
    let (target, target_id, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:02", "192.168.1.20", 24)],
    )
    .await;
    drop(target);
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == target_id && !e.online)
    })
    .await;
    assert!(!entry(&devices, &target_id).can_wake);
    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: target_id,
        },
    )
    .await;
    expect_error(&mut owner, "no waker online").await;
    expect_silence(&mut foreign, Duration::from_millis(200)).await;
}

#[tokio::test]
async fn wake_online_target_and_foreign_device_are_rejected() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (_host, host_id, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.1.10", 24)],
    )
    .await;
    send(
        &mut owner,
        &SignalMessage::WakeDevice { device_id: host_id },
    )
    .await;
    expect_error(&mut owner, "device online").await;

    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: "no-such-device".to_string(),
        },
    )
    .await;
    expect_error(&mut owner, "device not linked").await;
}

#[tokio::test]
async fn wake_old_host_without_ifaces_is_no_waker_and_keeps_target_ifaces() {
    let (url, db) = spawn_server_with_db().await;
    let mut owner = wake_owner(&url).await;
    let (_old_host, _, _) = wake_host(&url, &mut owner, None, Vec::new()).await;
    let (target, target_id, creds) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:02", "192.168.1.20", 24)],
    )
    .await;
    assert_eq!(db.device_ifaces(&target_id).expect("ifaces").len(), 1);
    drop(target);
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == target_id && !e.online)
    })
    .await;
    assert!(
        !entry(&devices, &target_id).can_wake,
        "old host is no waker"
    );

    // Повторная регистрация с пустым списком не стирает сохранённые карты.
    let mut again = connect(&url).await;
    hello(&mut again, Role::Host).await;
    send(
        &mut again,
        &SignalMessage::HostRegister {
            name: "Wake Host".to_string(),
            device: Some(creds),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    assert!(matches!(
        recv(&mut again).await,
        SignalMessage::Registered { .. }
    ));
    assert_eq!(db.device_ifaces(&target_id).expect("ifaces").len(), 1);
}

/// D92: ОС хоста из `HostRegister` видна владельцу в списке устройств;
/// повторная регистрация без `os` прежнее значение не стирает.
#[tokio::test]
async fn host_os_is_stored_listed_and_kept_by_registration_without_os() {
    use proto::control::HostOs;
    let (url, db) = spawn_server_with_db().await;
    let mut owner = wake_owner(&url).await;
    let (host, host_id, creds) = wake_host(&url, &mut owner, None, Vec::new()).await;
    assert_eq!(db.host_os(&host_id).expect("os"), None);
    drop(host);

    let mut win = connect(&url).await;
    hello(&mut win, Role::Host).await;
    send(
        &mut win,
        &SignalMessage::HostRegister {
            name: "Wake Host".to_string(),
            device: Some(creds.clone()),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: Some(HostOs::Windows),
        },
    )
    .await;
    assert!(matches!(
        recv(&mut win).await,
        SignalMessage::Registered { .. }
    ));
    let devices = wait_devices(&mut owner, |d| {
        d.iter()
            .any(|e| e.device_id == host_id && e.online && e.os.is_some())
    })
    .await;
    assert_eq!(entry(&devices, &host_id).os, Some(HostOs::Windows));
    drop(win);

    let mut old = connect(&url).await;
    hello(&mut old, Role::Host).await;
    send(
        &mut old,
        &SignalMessage::HostRegister {
            name: "Wake Host".to_string(),
            device: Some(creds),
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    assert!(matches!(
        recv(&mut old).await,
        SignalMessage::Registered { .. }
    ));
    assert_eq!(
        db.host_os(&host_id).expect("os").as_deref(),
        Some("windows")
    );
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == host_id && e.online)
    })
    .await;
    assert_eq!(entry(&devices, &host_id).os, Some(HostOs::Windows));
}

// ---------------------------------------------------------------------
// D84: «ручные» устройства Wake-on-LAN
// ---------------------------------------------------------------------

async fn add_manual(ws: &mut WsStream, name: &str, mac: &str, network: &str, prefix: u8) {
    send(
        ws,
        &SignalMessage::AddManualDevice {
            name: name.to_string(),
            mac: mac.to_string(),
            network: network.to_string(),
            prefix,
        },
    )
    .await;
}

#[tokio::test]
async fn list_wake_networks_returns_network_with_host_name() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (_host, _, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.88.10", 24)],
    )
    .await;
    send(&mut owner, &SignalMessage::ListWakeNetworks).await;
    match recv(&mut owner).await {
        SignalMessage::WakeNetworks { networks } => assert_eq!(
            networks,
            vec![proto::signal::WakeNetwork {
                network: "192.168.88.0".to_string(),
                prefix: 24,
                label: "Wake Host".to_string(),
            }]
        ),
        other => panic!("expected wake_networks, got {other:?}"),
    }
}

#[tokio::test]
async fn manual_device_is_listed_wakeable_and_woken_by_host() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (mut waker, _, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.88.10", 24)],
    )
    .await;
    add_manual(
        &mut owner,
        "  NAS  ",
        "AA-BB-CC-DD-EE-01",
        "192.168.88.0",
        24,
    )
    .await;
    let devices = recv_devices(&mut owner).await;
    let manual = devices
        .iter()
        .find(|d| d.kind == proto::signal::DeviceKind::Manual)
        .expect("manual entry");
    assert_eq!(manual.name, "NAS");
    assert!(!manual.online);
    assert!(manual.can_wake);
    let manual_id = manual.device_id.clone();

    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: manual_id.clone(),
        },
    )
    .await;
    match recv(&mut waker).await {
        SignalMessage::SendWake { targets } => assert_eq!(
            targets,
            vec![proto::signal::WakeTarget {
                mac: "aa:bb:cc:dd:ee:01".to_string(),
                broadcast: "192.168.88.255".to_string(),
            }]
        ),
        other => panic!("expected send_wake, got {other:?}"),
    }
    assert_eq!(
        recv(&mut owner).await,
        SignalMessage::WakeSent {
            device_id: manual_id.clone(),
            wakers: 1
        }
    );

    // Переименование и забывание.
    send(
        &mut owner,
        &SignalMessage::RenameDevice {
            device_id: manual_id.clone(),
            alias: Some("Backup NAS".to_string()),
        },
    )
    .await;
    let devices = recv_devices(&mut owner).await;
    assert_eq!(entry(&devices, &manual_id).name, "Backup NAS");

    send(
        &mut owner,
        &SignalMessage::ForgetDevice {
            device_id: manual_id.clone(),
        },
    )
    .await;
    let devices = recv_devices(&mut owner).await;
    assert!(devices.iter().all(|d| d.device_id != manual_id));
}

#[tokio::test]
async fn add_manual_device_rejects_bad_input() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (_host, _, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.88.10", 24)],
    )
    .await;
    add_manual(&mut owner, "   ", "aa:bb:cc:dd:ee:01", "192.168.88.0", 24).await;
    expect_error(&mut owner, "invalid name").await;
    add_manual(&mut owner, "NAS", "not-a-mac", "192.168.88.0", 24).await;
    expect_error(&mut owner, "invalid mac").await;
    add_manual(&mut owner, "NAS", "aa:bb:cc:dd:ee:01", "10.0.0.0", 24).await;
    expect_error(&mut owner, "unknown network").await;
    add_manual(&mut owner, "NAS", "aa:bb:cc:dd:ee:01", "192.168.88.0", 16).await;
    expect_error(&mut owner, "unknown network").await;

    add_manual(&mut owner, "NAS", "aa:bb:cc:dd:ee:01", "192.168.88.0", 24).await;
    let _ = recv_devices(&mut owner).await;
    add_manual(&mut owner, "NAS 2", "AA:BB:CC:DD:EE:01", "192.168.88.0", 24).await;
    expect_error(&mut owner, "duplicate mac").await;
}

#[tokio::test]
async fn manual_device_without_online_waker_gives_no_waker_error() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (host, host_id, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.88.10", 24)],
    )
    .await;
    add_manual(&mut owner, "NAS", "aa:bb:cc:dd:ee:01", "192.168.88.0", 24).await;
    let devices = recv_devices(&mut owner).await;
    let manual_id = devices
        .iter()
        .find(|d| d.kind == proto::signal::DeviceKind::Manual)
        .expect("manual")
        .device_id
        .clone();
    drop(host);
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == host_id && !e.online)
    })
    .await;
    assert!(!entry(&devices, &manual_id).can_wake);
    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: manual_id,
        },
    )
    .await;
    expect_error(&mut owner, "no waker online").await;
}

// ---------------------------------------------------------------------
// D85: роутер-будильник (GET /wake/poll)
// ---------------------------------------------------------------------

/// Простой HTTP/1.1 GET по сырому TCP (отдельного HTTP-клиента в
/// dev-зависимостях нет). Возвращает (статус, заголовки, тело).
async fn http_get(ws_url: &str, path: &str, bearer: Option<&str>) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = ws_url
        .strip_prefix("ws://")
        .and_then(|rest| rest.split('/').next())
        .expect("ws url");
    let mut stream = TcpStream::connect(addr).await.expect("tcp connect");
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut raw = String::new();
    timeout(RECV_TIMEOUT, stream.read_to_string(&mut raw))
        .await
        .expect("read timed out")
        .expect("read response");
    let (head, body) = raw.split_once("\r\n\r\n").expect("http response");
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("status");
    (status, head.to_ascii_lowercase(), body.to_string())
}

async fn add_router(ws: &mut WsStream, name: &str, network: &str, prefix: u8) -> (String, String) {
    send(
        ws,
        &SignalMessage::AddRouterWaker {
            name: name.to_string(),
            network: network.to_string(),
            prefix,
        },
    )
    .await;
    match recv(ws).await {
        SignalMessage::RouterWakerAdded { device_id, token } => (device_id, token),
        other => panic!("expected router_waker_added, got {other:?}"),
    }
}

#[tokio::test]
async fn add_router_waker_rejects_bad_input_and_lists_offline_router() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (_host, _, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.88.10", 24)],
    )
    .await;
    send(
        &mut owner,
        &SignalMessage::AddRouterWaker {
            name: "  ".to_string(),
            network: "192.168.88.0".to_string(),
            prefix: 24,
        },
    )
    .await;
    expect_error(&mut owner, "invalid name").await;
    send(
        &mut owner,
        &SignalMessage::AddRouterWaker {
            name: "R".to_string(),
            network: "10.0.0.0".to_string(),
            prefix: 24,
        },
    )
    .await;
    expect_error(&mut owner, "unknown network").await;

    let (router_id, token) = add_router(&mut owner, "MikroTik", "192.168.88.0", 24).await;
    assert!(!token.is_empty());
    let devices = recv_devices(&mut owner).await;
    let router = entry(&devices, &router_id);
    assert_eq!(router.kind, proto::signal::DeviceKind::Router);
    assert_eq!(router.name, "MikroTik");
    assert!(!router.online && !router.can_wake);

    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: router_id,
        },
    )
    .await;
    expect_error(&mut owner, "device not wakeable").await;
}

#[tokio::test]
async fn wake_poll_rejects_missing_and_foreign_tokens() {
    let url = spawn_server().await;
    let (status, _, body) = http_get(&url, "/wake/poll", None).await;
    assert_eq!((status, body.as_str()), (401, ""));
    let (status, _, body) = http_get(&url, "/wake/poll", Some("nope")).await;
    assert_eq!((status, body.as_str()), (401, ""));
}

#[tokio::test]
async fn router_poll_delivers_macs_of_manual_and_host_targets_once() {
    let url = spawn_server().await;
    let mut owner = wake_owner(&url).await;
    let (host, host_id, _) = wake_host(
        &url,
        &mut owner,
        None,
        vec![nic("aa:00:00:00:00:01", "192.168.88.10", 24)],
    )
    .await;
    let (router_id, token) = add_router(&mut owner, "MikroTik", "192.168.88.0", 24).await;
    let _ = recv_devices(&mut owner).await;
    add_manual(&mut owner, "NAS", "AA-BB-CC-DD-EE-01", "192.168.88.0", 24).await;
    let devices = recv_devices(&mut owner).await;
    let manual_id = devices
        .iter()
        .find(|d| d.kind == proto::signal::DeviceKind::Manual)
        .expect("manual")
        .device_id
        .clone();

    // Хост уходит офлайн: онлайн-будильников нет, роутер ещё не опрашивал.
    drop(host);
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == host_id && !e.online)
    })
    .await;
    assert!(!entry(&devices, &manual_id).can_wake);
    assert!(!entry(&devices, &host_id).can_wake);

    // Первый опрос: пустой ответ и push с онлайн-роутером.
    let (status, head, body) = http_get(&url, "/wake/poll", Some(&token)).await;
    assert_eq!((status, body.as_str()), (200, ""));
    assert!(head.contains("text/plain; charset=utf-8"));
    assert!(head.contains("cache-control: no-store"));
    let devices = wait_devices(&mut owner, |d| {
        d.iter().any(|e| e.device_id == router_id && e.online)
    })
    .await;
    assert!(entry(&devices, &manual_id).can_wake);
    assert!(entry(&devices, &host_id).can_wake);
    assert!(!entry(&devices, &router_id).can_wake);

    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: manual_id.clone(),
        },
    )
    .await;
    assert_eq!(
        recv(&mut owner).await,
        SignalMessage::WakeSent {
            device_id: manual_id,
            wakers: 1
        }
    );
    let (status, _, body) = http_get(&url, "/wake/poll", Some(&token)).await;
    assert_eq!((status, body.as_str()), (200, "aa:bb:cc:dd:ee:01"));
    let (status, _, body) = http_get(&url, "/wake/poll", Some(&token)).await;
    assert_eq!((status, body.as_str()), (200, ""));

    // Выключенный хост с картой в той же сети тоже ставится в очередь.
    send(
        &mut owner,
        &SignalMessage::WakeDevice {
            device_id: host_id.clone(),
        },
    )
    .await;
    assert_eq!(
        recv(&mut owner).await,
        SignalMessage::WakeSent {
            device_id: host_id,
            wakers: 1
        }
    );
    let (_, _, body) = http_get(&url, "/wake/poll", Some(&token)).await;
    assert_eq!(body, "aa:00:00:00:00:01");

    // Забытый роутер больше не авторизуется.
    send(
        &mut owner,
        &SignalMessage::ForgetDevice {
            device_id: router_id.clone(),
        },
    )
    .await;
    let devices = recv_devices(&mut owner).await;
    assert!(devices.iter().all(|d| d.device_id != router_id));
    let (status, _, body) = http_get(&url, "/wake/poll", Some(&token)).await;
    assert_eq!((status, body.as_str()), (401, ""));
}

// ---- U2: displacing offline duplicates on PIN join ----

const U2_MAC: &str = "AA:BB:CC:00:00:01";

/// Registers a host (no credentials) with the given name and MAC.
async fn u2_register(url: &str, name: &str, mac: &str) -> (WsStream, String, String) {
    let mut host = connect(url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: name.to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: vec![proto::signal::NetIface {
                mac: mac.to_string(),
                ipv4: "10.0.0.5".to_string(),
                prefix: 24,
            }],
            os: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host, host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    }
}

/// Joins by PIN as `client` and returns the `Devices` push that follows.
async fn u2_join(
    client: &mut WsStream,
    host: &mut WsStream,
    pin: String,
) -> Vec<proto::signal::DeviceEntry> {
    send(client, &SignalMessage::Join { pin }).await;
    let session_id = match recv(client).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    let devices = recv_devices(client).await;
    assert!(matches!(recv(host).await, SignalMessage::PeerJoined { .. }));
    send(
        client,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    // Host hears Bye (a PIN rotation may come first); owner gets a push.
    loop {
        match recv(host).await {
            SignalMessage::Bye { .. } => break,
            SignalMessage::PinChanged { .. } => continue,
            other => panic!("unexpected host message {other:?}"),
        }
    }
    let _ = recv_devices(client).await;
    devices
}

async fn u2_owner(url: &str) -> WsStream {
    let mut client = connect(url).await;
    hello(&mut client, Role::Client).await;
    client_auth_owner(&mut client, None).await;
    client
}

async fn u2_rename(client: &mut WsStream, device_id: &str, alias: &str) {
    send(
        client,
        &SignalMessage::RenameDevice {
            device_id: device_id.to_string(),
            alias: Some(alias.to_string()),
        },
    )
    .await;
    let _ = recv_devices(client).await;
}

/// Owner links offline A (name "VM", MAC), names it, A goes away.
async fn u2_owner_with_offline_a(url: &str, a_name: &str, a_mac: &str) -> (WsStream, String) {
    let (mut host_a, a_id, pin_a) = u2_register(url, a_name, a_mac).await;
    let mut owner = u2_owner(url).await;
    u2_join(&mut owner, &mut host_a, pin_a).await;
    u2_rename(&mut owner, &a_id, "Тестовая ВМ").await;
    drop(host_a);
    let devices = recv_devices(&mut owner).await;
    assert!(!devices[0].online);
    (owner, a_id)
}

#[tokio::test]
async fn pin_join_displaces_offline_duplicate_and_moves_alias() {
    let (url, db) = spawn_server_with_db().await;
    let (mut owner, a_id) = u2_owner_with_offline_a(&url, "VM", U2_MAC).await;

    let (mut host_b, b_id, pin_b) = u2_register(&url, "VM", &U2_MAC.to_lowercase()).await;
    send(&mut owner, &SignalMessage::Join { pin: pin_b }).await;
    assert!(matches!(
        recv(&mut owner).await,
        SignalMessage::Joined { .. }
    ));
    let devices = recv_devices(&mut owner).await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, b_id);
    assert_eq!(devices[0].alias.as_deref(), Some("Тестовая ВМ"));
    assert!(matches!(
        recv(&mut host_b).await,
        SignalMessage::PeerJoined { .. }
    ));
    assert_ne!(a_id, b_id);
    assert!(db.owners_of_device(&a_id).expect("owners").is_empty());
    assert!(db.device(&a_id).expect("device").is_some());
}

#[tokio::test]
async fn pin_join_keeps_online_duplicate() {
    let url = spawn_server().await;
    let (mut host_a, a_id, pin_a) = u2_register(&url, "VM", U2_MAC).await;
    let mut owner = u2_owner(&url).await;
    u2_join(&mut owner, &mut host_a, pin_a).await;

    let (mut host_b, b_id, pin_b) = u2_register(&url, "VM", U2_MAC).await;
    send(&mut owner, &SignalMessage::Join { pin: pin_b }).await;
    assert!(matches!(
        recv(&mut owner).await,
        SignalMessage::Joined { .. }
    ));
    let devices = recv_devices(&mut owner).await;
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().any(|d| d.device_id == a_id && d.online));
    assert!(devices.iter().any(|d| d.device_id == b_id));
    assert!(matches!(
        recv(&mut host_b).await,
        SignalMessage::PeerJoined { .. }
    ));
}

#[tokio::test]
async fn pin_join_displacement_does_not_touch_other_owners() {
    let (url, db) = spawn_server_with_db().await;
    let (mut host_a, a_id, pin_a) = u2_register(&url, "VM", U2_MAC).await;
    let mut owner1 = u2_owner(&url).await;
    u2_join(&mut owner1, &mut host_a, pin_a).await;
    // Second owner is linked straight in the database (A's PIN may have
    // rotated after the first session).
    drop(host_a);
    let _ = recv_devices(&mut owner1).await;
    db.insert_owner("second", 1).expect("owner");
    db.link_device("second", &a_id, 1).expect("link");

    let (mut host_b, b_id, pin_b) = u2_register(&url, "VM", U2_MAC).await;
    send(&mut owner1, &SignalMessage::Join { pin: pin_b }).await;
    assert!(matches!(
        recv(&mut owner1).await,
        SignalMessage::Joined { .. }
    ));
    let devices = recv_devices(&mut owner1).await;
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, b_id);
    assert!(matches!(
        recv(&mut host_b).await,
        SignalMessage::PeerJoined { .. }
    ));
    assert_eq!(db.owners_of_device(&a_id).expect("owners"), ["second"]);
}

#[tokio::test]
async fn pin_join_with_other_name_keeps_device() {
    let url = spawn_server().await;
    let (mut owner, a_id) = u2_owner_with_offline_a(&url, "VM", U2_MAC).await;

    let (mut host_b, b_id, pin_b) = u2_register(&url, "Other", U2_MAC).await;
    send(&mut owner, &SignalMessage::Join { pin: pin_b }).await;
    assert!(matches!(
        recv(&mut owner).await,
        SignalMessage::Joined { .. }
    ));
    let devices = recv_devices(&mut owner).await;
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().any(|d| d.device_id == a_id));
    let b = devices.iter().find(|d| d.device_id == b_id).expect("b");
    assert_eq!(b.alias, None);
    assert!(matches!(
        recv(&mut host_b).await,
        SignalMessage::PeerJoined { .. }
    ));
}

// ---------------------------------------------------------------------
// VM-5: личная настройка «подключаться в режиме просмотра»
// ---------------------------------------------------------------------

async fn set_view_only(ws: &mut WsStream, device_id: &str, on: bool) {
    send(
        ws,
        &SignalMessage::SetDeviceViewOnly {
            device_id: device_id.to_string(),
            on,
        },
    )
    .await;
}

/// `ConnectDevice` владельца `owner`; возвращает `view_only` из `PeerJoined`
/// хоста и завершает сеанс.
async fn connect_device_view_only(owner: &mut WsStream, host: &mut WsStream, id: &str) -> bool {
    send(
        owner,
        &SignalMessage::ConnectDevice {
            device_id: id.to_string(),
        },
    )
    .await;
    // Пуши `Devices` от сеансов другого владельца могли прийти раньше.
    let session_id = loop {
        match recv(owner).await {
            SignalMessage::Joined { session_id, .. } => break session_id,
            SignalMessage::Devices { .. } => {}
            other => panic!("expected joined, got {other:?}"),
        }
    };
    let view_only = match recv(host).await {
        SignalMessage::PeerJoined { view_only, .. } => view_only,
        other => panic!("expected peer_joined, got {other:?}"),
    };
    send(
        owner,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    assert!(matches!(recv(host).await, SignalMessage::Bye { .. }));
    // Пуши `Devices` (busy/idle) владельцу до конца сеанса не нужны.
    let _ = wait_devices(owner, |d| d.iter().any(|e| e.online && !e.busy)).await;
    view_only
}

#[tokio::test]
async fn set_device_view_only_is_reflected_in_devices_and_connect_carries_it() {
    let url = spawn_server().await;
    let (mut host, host_id, _creds, mut owner, _token) = host_linked_to_connected_owner(&url).await;

    set_view_only(&mut owner, &host_id, true).await;
    let devices = recv_devices(&mut owner).await;
    assert!(devices[0].view_only);

    assert!(connect_device_view_only(&mut owner, &mut host, &host_id).await);

    set_view_only(&mut owner, &host_id, false).await;
    let devices = recv_devices(&mut owner).await;
    assert!(!devices[0].view_only);
    assert!(!connect_device_view_only(&mut owner, &mut host, &host_id).await);
}

#[tokio::test]
async fn set_device_view_only_rejects_foreign_unknown_and_anonymous() {
    let url = spawn_server().await;
    let (_host, host_id, _creds, mut owner, _token) = host_linked_to_connected_owner(&url).await;

    let mut stranger = connect(&url).await;
    hello(&mut stranger, Role::Client).await;
    client_auth_owner(&mut stranger, None).await;
    set_view_only(&mut stranger, &host_id, true).await;
    expect_error(&mut stranger, "device not linked").await;
    set_view_only(&mut stranger, "no-such-device", true).await;
    expect_error(&mut stranger, "device not linked").await;

    // Флаг настоящего владельца не изменился.
    send(&mut owner, &SignalMessage::ListDevices).await;
    let devices = recv_devices(&mut owner).await;
    assert!(!devices[0].view_only);

    let mut anonymous = connect(&url).await;
    hello(&mut anonymous, Role::Client).await;
    client_auth(&mut anonymous, None).await;
    set_view_only(&mut anonymous, &host_id, true).await;
    expect_error(&mut anonymous, "not authenticated").await;
}

#[tokio::test]
async fn view_only_flag_of_one_owner_does_not_affect_another() {
    let (url, db) = spawn_server_with_db().await;
    let (mut host, host_id, _creds, mut owner_a, _token) =
        host_linked_to_connected_owner(&url).await;
    db.insert_owner("other", 1).expect("owner");
    db.link_device("other", &host_id, 1).expect("link");
    db.insert_token(
        "other",
        "other-token-id",
        &rcdesk_server::devices::hash_secret("other-secret"),
        "B",
        1,
    )
    .expect("token");
    let mut owner_b = connect(&url).await;
    hello(&mut owner_b, Role::Client).await;
    client_auth_owner(&mut owner_b, Some("other-secret".to_string())).await;

    set_view_only(&mut owner_a, &host_id, true).await;
    assert!(recv_devices(&mut owner_a).await[0].view_only);

    send(&mut owner_b, &SignalMessage::ListDevices).await;
    assert!(!recv_devices(&mut owner_b).await[0].view_only);
    assert!(!connect_device_view_only(&mut owner_b, &mut host, &host_id).await);
    assert!(connect_device_view_only(&mut owner_a, &mut host, &host_id).await);
}

#[tokio::test]
async fn pin_join_carries_flag_only_for_an_existing_link() {
    let (url, db) = spawn_server_with_db().await;
    let mut host = connect(&url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "Test Host".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    let (host_id, pin) = match recv(&mut host).await {
        SignalMessage::Registered { host_id, pin, .. } => (host_id, pin),
        other => panic!("expected registered, got {other:?}"),
    };
    db.insert_owner("o1", 1).expect("owner");
    db.link_device("o1", &host_id, 1).expect("link");
    assert!(db.set_view_only("o1", &host_id, true).expect("flag"));
    db.insert_token(
        "o1",
        "o1-token-id",
        &rcdesk_server::devices::hash_secret("o1-secret"),
        "B",
        1,
    )
    .expect("token");

    // Залогиненный владелец со связью: флаг пары доходит до хоста.
    let mut owner = connect(&url).await;
    hello(&mut owner, Role::Client).await;
    client_auth_owner(&mut owner, Some("o1-secret".to_string())).await;
    send(&mut owner, &SignalMessage::Join { pin: pin.clone() }).await;
    let session_id = match recv(&mut owner).await {
        SignalMessage::Joined { session_id, .. } => session_id,
        other => panic!("expected joined, got {other:?}"),
    };
    match recv(&mut host).await {
        SignalMessage::PeerJoined { view_only, .. } => assert!(view_only),
        other => panic!("expected peer_joined, got {other:?}"),
    }
    send(
        &mut owner,
        &SignalMessage::Bye {
            session_id,
            reason: None,
        },
    )
    .await;
    assert!(matches!(recv(&mut host).await, SignalMessage::Bye { .. }));

    // Новый владелец без связи (первая привязка по PIN): флаг `false`.
    let mut fresh = connect(&url).await;
    hello(&mut fresh, Role::Client).await;
    client_auth_owner(&mut fresh, None).await;
    send(&mut fresh, &SignalMessage::Join { pin }).await;
    match recv(&mut fresh).await {
        SignalMessage::Joined { .. } => {}
        other => panic!("expected joined, got {other:?}"),
    }
    match recv(&mut host).await {
        SignalMessage::PeerJoined { view_only, .. } => assert!(!view_only),
        other => panic!("expected peer_joined, got {other:?}"),
    }
}

// --- AD-1b (D94): закрытый контур техподдержки ---

use rcdesk_server::ad::{AdCheckFuture, AdError, AdFuture, AdUser, Directory};

/// Каталог-заглушка: `ivan` и `petr` -- допущенные доменные учётки.
struct StubDirectory;

impl Directory for StubDirectory {
    fn authenticate<'a>(&'a self, login: &'a str, _password: &'a str) -> AdFuture<'a> {
        let result = match login {
            "ivan" => Ok(AdUser {
                guid: "g1".to_string(),
                sam: "ivan".to_string(),
                display_name: Some("Иван".to_string()),
            }),
            "petr" => Ok(AdUser {
                guid: "g2".to_string(),
                sam: "petr".to_string(),
                display_name: None,
            }),
            _ => Err(AdError::Rejected),
        };
        Box::pin(async move { result })
    }

    fn still_allowed<'a>(&'a self, _guid: &'a str) -> AdCheckFuture<'a> {
        Box::pin(async { Ok(true) })
    }
}

/// Сервер в AD-режиме (каталог-заглушка) и доступ к его БД.
async fn spawn_ad_server() -> (String, Db) {
    spawn_ad_server_with(false).await
}

/// То же, но с флагом `RCDESK_AD_CONFIRM` (AD-4) явным параметром.
async fn spawn_ad_server_with(ad_confirm: bool) -> (String, Db) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let registry = Registry::new();
    let db = Db::in_memory().expect("open in-memory db");
    let db_handle = db.clone();
    let webauthn = rcdesk_server::passkeys::build_webauthn("localhost", "http://localhost:5173")
        .expect("build webauthn");
    let directory: rcdesk_server::ad::SharedDirectory = std::sync::Arc::new(StubDirectory);
    tokio::spawn(async move {
        axum::serve(
            listener,
            rcdesk_server::app::app_with_directory(
                registry,
                IceConfig::from_env(),
                db,
                webauthn,
                std::sync::Arc::new(rcdesk_server::mail::DisabledMailer),
                Vec::new(),
                Some(directory),
                ad_confirm,
            )
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    (format!("ws://{addr}/ws"), db_handle)
}

/// Вход доменной учёткой; возвращает токен и список устройств из `Authenticated`.
async fn ad_login(ws: &mut WsStream, login: &str) -> (String, Vec<proto::signal::DeviceEntry>) {
    send(
        ws,
        &SignalMessage::AdLogin {
            login: login.to_string(),
            password: "pw".to_string(),
        },
    )
    .await;
    match recv(ws).await {
        SignalMessage::Authenticated {
            token: Some(token),
            devices,
            ad_login: true,
            ..
        } => (token, devices),
        other => panic!("expected authenticated via ad, got {other:?}"),
    }
}

async fn ad_client(url: &str, login: &str) -> (WsStream, String, Vec<proto::signal::DeviceEntry>) {
    let mut ws = connect(url).await;
    hello(&mut ws, Role::Client).await;
    let (token, devices) = ad_login(&mut ws, login).await;
    (ws, token, devices)
}

/// Регистрирует новый хост; возвращает соединение и `host_id`.
async fn register_host_id(url: &str) -> (WsStream, String) {
    let mut host = connect(url).await;
    hello(&mut host, Role::Host).await;
    send(
        &mut host,
        &SignalMessage::HostRegister {
            name: "PC".to_string(),
            device: None,
            session_id: None,
            pin_rotation: false,
            ifaces: Vec::new(),
            os: None,
        },
    )
    .await;
    match recv(&mut host).await {
        SignalMessage::Registered { host_id, .. } => (host, host_id),
        other => panic!("expected registered, got {other:?}"),
    }
}

async fn expect_devices(ws: &mut WsStream) -> Vec<proto::signal::DeviceEntry> {
    match recv(ws).await {
        SignalMessage::Devices { devices } => devices,
        other => panic!("expected devices, got {other:?}"),
    }
}

#[tokio::test]
async fn ad_server_shares_hosts_with_every_ad_owner_and_pushes_new_ones() {
    let (url, db) = spawn_ad_server().await;
    let (_early_host, early_id) = register_host_id(&url).await;

    // Хост был до входа: первый вход привязывает его.
    let (mut ivan, _, ivan_devices) = ad_client(&url, "ivan").await;
    assert_eq!(ivan_devices.len(), 1);
    assert_eq!(ivan_devices[0].device_id, early_id);
    assert!(ivan_devices[0].online);
    let (mut petr, _, petr_devices) = ad_client(&url, "petr").await;
    assert_eq!(petr_devices.len(), 1);

    // Новый хост: оба онлайн-владельца получают обновлённый `Devices`.
    let (_late_host, late_id) = register_host_id(&url).await;
    for ws in [&mut ivan, &mut petr] {
        let devices = expect_devices(ws).await;
        let ids: Vec<_> = devices.iter().map(|d| d.device_id.as_str()).collect();
        assert!(ids.contains(&early_id.as_str()) && ids.contains(&late_id.as_str()));
        assert_eq!(devices.len(), 2);
    }

    // Повторный вход не плодит привязки.
    drop(petr);
    let (_petr_again, _, again) = ad_client(&url, "petr").await;
    assert_eq!(again.len(), 2);
    let owners = db.admin_owner_rows().expect("owners");
    assert_eq!(owners.len(), 2, "ровно два владельца-учётки");
    for owner in owners {
        assert_eq!(
            db.devices_for_owner(&owner.owner_id)
                .expect("devices")
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn host_registered_without_ad_mode_is_not_linked_to_anyone() {
    let (url, db) = spawn_server_with_db().await;
    let mut owner = connect(&url).await;
    hello(&mut owner, Role::Client).await;
    client_auth_owner(&mut owner, None).await;

    let (_host, host_id) = register_host_id(&url).await;

    let owners = db.admin_owner_rows().expect("owners");
    assert_eq!(owners.len(), 1);
    assert!(db
        .devices_for_owner(&owners[0].owner_id)
        .expect("devices")
        .is_empty());
    assert!(db.owners_of_device(&host_id).expect("owners").is_empty());
}

#[tokio::test]
async fn ad_owner_connects_to_any_host_and_the_session_log_names_the_actor() {
    let (url, db) = spawn_ad_server().await;
    let (mut host, host_id) = register_host_id(&url).await;
    let (mut ivan, _, _) = ad_client(&url, "ivan").await;

    send(
        &mut ivan,
        &SignalMessage::ConnectDevice {
            device_id: host_id.clone(),
        },
    )
    .await;
    let session_id = match recv(&mut ivan).await {
        SignalMessage::Joined {
            session_id,
            device_id,
            ..
        } => {
            assert_eq!(device_id, Some(host_id));
            session_id
        }
        other => panic!("expected joined, got {other:?}"),
    };
    match recv(&mut host).await {
        SignalMessage::PeerJoined { .. } => {}
        other => panic!("expected peer_joined, got {other:?}"),
    }
    assert_eq!(
        db.session_actor(&session_id).expect("actor"),
        Some(Some("ivan (Иван)".to_string()))
    );
}

#[tokio::test]
async fn forget_device_in_ad_mode_refuses_online_and_removes_offline_for_everyone() {
    let (url, db) = spawn_ad_server().await;
    let (host, host_id) = register_host_id(&url).await;
    let (mut ivan, _, _) = ad_client(&url, "ivan").await;
    let (mut petr, _, _) = ad_client(&url, "petr").await;

    send(
        &mut ivan,
        &SignalMessage::ForgetDevice {
            device_id: host_id.clone(),
        },
    )
    .await;
    expect_error(&mut ivan, "device is online").await;
    assert!(db.device(&host_id).expect("device").is_some());

    // Хост ушёл: оба получают `Devices` с online = false.
    drop(host);
    for ws in [&mut ivan, &mut petr] {
        let devices = expect_devices(ws).await;
        assert_eq!(devices.len(), 1);
        assert!(!devices[0].online);
    }
    send(
        &mut ivan,
        &SignalMessage::ForgetDevice {
            device_id: host_id.clone(),
        },
    )
    .await;
    for ws in [&mut ivan, &mut petr] {
        assert!(expect_devices(ws).await.is_empty());
    }
    assert!(db.device(&host_id).expect("device").is_none());
    for owner in db.admin_owner_rows().expect("owners") {
        assert!(db
            .devices_for_owner(&owner.owner_id)
            .expect("devices")
            .is_empty());
    }
}

#[tokio::test]
async fn ad_mode_disables_every_owner_creating_message_and_creates_no_owner() {
    let (url, db) = spawn_ad_server().await;
    let (_host, pin) = register_plain_host(&url).await;
    let mut anon = connect(&url).await;
    hello(&mut anon, Role::Client).await;
    client_auth(&mut anon, None).await;

    let messages = [
        SignalMessage::Join { pin },
        SignalMessage::PasskeyRegisterStart,
        SignalMessage::PasskeyRegisterFinish {
            credential: "{}".to_string(),
        },
        SignalMessage::PasskeyLoginStart,
        SignalMessage::PasskeyLoginFinish {
            credential: "{}".to_string(),
        },
        SignalMessage::EmailCodeRequest {
            email: "a@b.co".to_string(),
        },
        SignalMessage::EmailCodeConfirm {
            email: "a@b.co".to_string(),
            code: "123456".to_string(),
            password: "long-enough-pass-1".to_string(),
            purpose: None,
        },
        SignalMessage::PasswordLogin {
            email: "a@b.co".to_string(),
            password: "long-enough-pass-1".to_string(),
        },
        SignalMessage::EmailChange {
            email: "a@b.co".to_string(),
            code: "123456".to_string(),
            password: "long-enough-pass-1".to_string(),
        },
        SignalMessage::AddManualDevice {
            name: "Probe".to_string(),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            network: "10.0.0.0".to_string(),
            prefix: 24,
        },
        SignalMessage::AddRouterWaker {
            name: "Probe".to_string(),
            network: "10.0.0.0".to_string(),
            prefix: 24,
        },
    ];
    for msg in &messages {
        send(&mut anon, msg).await;
        expect_error(&mut anon, "disabled in domain mode").await;
    }
    assert!(db.admin_owner_rows().expect("owners").is_empty());

    // Анонимное чтение -- как раньше: пусто.
    send(&mut anon, &SignalMessage::ListDevices).await;
    assert!(expect_devices(&mut anon).await.is_empty());
    assert!(db.admin_owner_rows().expect("owners").is_empty());
}

/// AD-4: `ConnectDevice` доменного владельца `login`; возвращает
/// `awaiting_consent` из `Joined` и `consent_from` из `PeerJoined`.
async fn ad_connect_consent(ad_confirm: bool, login: &str) -> (bool, Option<String>) {
    let (url, _db) = spawn_ad_server_with(ad_confirm).await;
    let (mut host, host_id) = register_host_id(&url).await;
    let (mut owner, _, _) = ad_client(&url, login).await;
    send(
        &mut owner,
        &SignalMessage::ConnectDevice { device_id: host_id },
    )
    .await;
    let awaiting = match recv(&mut owner).await {
        SignalMessage::Joined {
            awaiting_consent, ..
        } => awaiting_consent,
        other => panic!("expected joined, got {other:?}"),
    };
    let consent_from = match recv(&mut host).await {
        SignalMessage::PeerJoined { consent_from, .. } => consent_from,
        other => panic!("expected peer_joined, got {other:?}"),
    };
    (awaiting, consent_from)
}

#[tokio::test]
async fn ad_connect_with_confirm_flag_asks_the_host_to_get_consent() {
    let (awaiting, consent_from) = ad_connect_consent(true, "ivan").await;
    assert!(awaiting);
    assert_eq!(consent_from.as_deref(), Some("Иван"));
}

#[tokio::test]
async fn ad_connect_without_confirm_flag_has_no_consent() {
    let (awaiting, consent_from) = ad_connect_consent(false, "ivan").await;
    assert!(!awaiting);
    assert_eq!(consent_from, None);
}
