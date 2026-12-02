//! Интеграционный тест режима HTTPS (AD-2a): TLS-сервер на порту 0 с
//! самоподписанным сертификатом и веб-каталогом из temp; клиент `tokio-rustls`
//! доверяет именно этому сертификату и делает ручные HTTP/1.1 запросы.
#![cfg(feature = "https")]

use std::path::PathBuf;
use std::sync::Arc;

use rcdesk_server::app::lan_hub_app;
use rcdesk_server::db::Db;
use rcdesk_server::https::{cert, HttpsSettings, TlsSource};
use rcdesk_server::ice::IceConfig;
use rcdesk_server::mail::DisabledMailer;
use rcdesk_server::passkeys;
use rcdesk_server::registry::Registry;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

async fn get(addr: std::net::SocketAddr, trust: &[u8], path: &str) -> String {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(trust.to_vec()))
        .expect("root");
    let config = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", addr.port()))
        .await
        .expect("tcp");
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("rc.test").expect("name"), tcp)
        .await
        .expect("tls handshake: сертификат принят клиентом с доверием");
    let request = format!("GET {path} HTTP/1.1\r\nHost: rc.test\r\nConnection: close\r\n\r\n");
    tls.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    let _ = tls.read_to_end(&mut raw).await;
    String::from_utf8_lossy(&raw).into_owned()
}

#[tokio::test]
async fn https_mode_serves_web_dir_and_healthz_with_self_signed_cert() {
    let base: PathBuf =
        std::env::temp_dir().join(format!("rcdesk-https-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let web_dir = base.join("web");
    std::fs::create_dir_all(web_dir.join("assets")).unwrap();
    std::fs::write(web_dir.join("index.html"), "<html>rcdesk-index</html>").unwrap();
    std::fs::write(web_dir.join("assets/app.js"), "console.log(1)").unwrap();

    let settings = HttpsSettings {
        port: 0,
        tls: TlsSource::SelfSigned {
            dir: base.join("tls"),
            names: vec!["rc.test".into()],
        },
        web_dir: Some(web_dir),
    };
    let db = Db::open(&base.join("rcdesk.db")).expect("db");
    let router = lan_hub_app(
        Registry::new(),
        IceConfig::new(Vec::new(), Vec::new(), String::new(), 0),
        db,
        passkeys::build_webauthn("localhost", "https://localhost").expect("webauthn"),
        Arc::new(DisabledMailer),
    );
    let router = settings.with_web(router).expect("web");
    let (listener, fingerprint) = settings.bind().await.expect("bind");
    let addr = axum::serve::Listener::local_addr(&listener).expect("addr");
    let server = rcdesk_server::https::serve(listener, router);

    let trust = std::fs::read(base.join("tls").join(cert::CERT_FILE)).expect("cert file");
    assert_eq!(
        cert::cert_spki_sha256_hex(&trust).as_deref(),
        Some(fingerprint.as_str())
    );

    let index = get(addr, &trust, "/").await;
    assert!(index.starts_with("HTTP/1.1 200"), "{index}");
    assert!(index.contains("rcdesk-index"), "{index}");
    let js = get(addr, &trust, "/assets/app.js")
        .await
        .to_ascii_lowercase();
    assert!(js.contains("text/javascript"), "{js}");
    let health = get(addr, &trust, "/healthz").await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.trim_end().ends_with("ok"), "{health}");
    let missing = get(addr, &trust, "/nope").await;
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");

    server.abort();
    let _ = std::fs::remove_dir_all(&base);
}
