//! HTTPS-слушатель, самоподписанный сертификат и раздача веб-клиента (D47-3,
//! AD-2a). Общий код LAN-хаба хоста и режима `RCDESK_HTTPS_PORT` бинарника
//! `rcdesk-server`; включается фичей `https`.
//!
//! Переменные окружения режима HTTPS (читает [`HttpsSettings::from_env`]):
//! `RCDESK_HTTPS_PORT`, `RCDESK_TLS_CERT` + `RCDESK_TLS_KEY`,
//! `RCDESK_PUBLIC_NAMES`, `RCDESK_WEB_DIR`.

pub mod cert;
pub mod tls;
pub mod web;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::net::{Ipv4Addr, SocketAddr};

use anyhow::{bail, Context, Result};
use axum::serve::ListenerExt as _;
use axum::Router;
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;

/// Подкаталог рядом с БД для самоподписанного ключа и сертификата.
pub const TLS_SUBDIR: &str = "tls";
/// Глубина обхода `RCDESK_WEB_DIR` (защита от зацикливания, симлинки и так не идут).
const WEB_DIR_MAX_DEPTH: usize = 32;

/// Откуда берётся сертификат.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsSource {
    /// PEM-файлы: цепочка (лист первым) и ключ.
    Pem { cert: PathBuf, key: PathBuf },
    /// Самоподписанный: ключ и сертификат хранятся в `dir`; `names` -- SAN.
    SelfSigned { dir: PathBuf, names: Vec<String> },
}

/// Настройки режима HTTPS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpsSettings {
    pub port: u16,
    pub tls: TlsSource,
    pub web_dir: Option<PathBuf>,
}

/// Готовый TLS: конфигурация rustls и отпечаток SPKI листа.
pub struct TlsMaterial {
    pub config: Arc<ServerConfig>,
    /// SHA-256 от SubjectPublicKeyInfo, hex.
    pub fingerprint: String,
}

impl HttpsSettings {
    /// Читает переменные окружения процесса. `None` -- режим HTTPS выключен
    /// (`RCDESK_HTTPS_PORT` не задан). `db_path` -- `RCDESK_DB_PATH`: рядом с
    /// ним лежит каталог `tls/`.
    pub fn from_env(db_path: &Path) -> Result<Option<Self>> {
        Self::from_vars(|name| std::env::var(name).ok(), db_path, os_host_name())
    }

    /// То же с подставляемым источником переменных (тесты) и именем хоста ОС.
    pub fn from_vars(
        get: impl Fn(&str) -> Option<String>,
        db_path: &Path,
        host_name: Option<String>,
    ) -> Result<Option<Self>> {
        let get = |name: &str| get(name).filter(|value| !value.trim().is_empty());
        let Some(port) = get("RCDESK_HTTPS_PORT") else {
            return Ok(None);
        };
        let port: u16 = port
            .trim()
            .parse()
            .with_context(|| format!("RCDESK_HTTPS_PORT: «{port}» не номер порта"))?;
        let tls = match (get("RCDESK_TLS_CERT"), get("RCDESK_TLS_KEY")) {
            (Some(cert), Some(key)) => TlsSource::Pem {
                cert: PathBuf::from(cert),
                key: PathBuf::from(key),
            },
            (None, None) => {
                let dir = db_path
                    .parent()
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .join(TLS_SUBDIR);
                let listed =
                    parse_public_names(get("RCDESK_PUBLIC_NAMES").as_deref().unwrap_or(""));
                let names = if listed.is_empty() {
                    host_name.into_iter().collect()
                } else {
                    listed
                };
                TlsSource::SelfSigned { dir, names }
            }
            _ => bail!("RCDESK_TLS_CERT и RCDESK_TLS_KEY задаются вместе: задан только один"),
        };
        Ok(Some(Self {
            port,
            tls,
            web_dir: get("RCDESK_WEB_DIR").map(PathBuf::from),
        }))
    }

    /// Готовит TLS по настройкам (см. [`load_tls`]).
    pub fn load_tls(&self) -> Result<TlsMaterial> {
        load_tls(&self.tls)
    }
}

/// Имя хоста ОС без новых зависимостей: переменные окружения, затем `/etc/hostname`.
fn os_host_name() -> Option<String> {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .chain(std::fs::read_to_string("/etc/hostname").ok())
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
}

/// `RCDESK_PUBLIC_NAMES`: имена и IP через запятую; пробелы и пустые элементы
/// отбрасываются, повторы (без учёта регистра) схлопываются.
pub fn parse_public_names(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if !item.is_empty() && !out.iter().any(|seen| seen.eq_ignore_ascii_case(item)) {
            out.push(item.to_string());
        }
    }
    out
}

impl HttpsSettings {
    /// Занимает порт `0.0.0.0:<port>`; возвращает слушатель и отпечаток SPKI.
    pub async fn bind(&self) -> Result<(tls::TlsListener, String)> {
        let material = self.load_tls()?;
        let listener = tls::TlsListener::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, self.port)),
            material.config,
        )
        .await?;
        Ok((listener, material.fingerprint))
    }

    /// Фоллбэк роутера на каталог `RCDESK_WEB_DIR`, если он задан.
    pub fn with_web(&self, router: Router) -> Result<Router> {
        match &self.web_dir {
            Some(dir) => {
                let files = load_web_dir(dir)?;
                tracing::info!("web client: {} files from {}", files.len(), dir.display());
                Ok(router.fallback(web::static_handler(files)))
            }
            None => Ok(router),
        }
    }
}

/// Запускает `axum::serve` на TLS-слушателе (с `ConnectInfo<SocketAddr>`, как
/// в хабе: свой слушатель оборачивается в `tap_io`).
pub fn serve(listener: tls::TlsListener, router: Router) -> JoinHandle<()> {
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener.tap_io(|_| {}), service).await {
            tracing::error!("https server stopped: {err}");
        }
    })
}

/// Готовит TLS: читает PEM-пару либо загружает/создаёт самоподписанный.
pub fn load_tls(source: &TlsSource) -> Result<TlsMaterial> {
    match source {
        TlsSource::Pem { cert, key } => load_pem(cert, key),
        TlsSource::SelfSigned { dir, names } => {
            let mut sans = vec!["localhost".to_string()];
            for name in names {
                if !sans.iter().any(|seen| seen.eq_ignore_ascii_case(name)) {
                    sans.push(name.clone());
                }
            }
            let stamp = sans.join(",");
            let identity = cert::load_identity_with(dir, Some(&stamp), |key| {
                cert::generate_cert_for_names(key, sans.clone())
            })?;
            Ok(TlsMaterial {
                config: tls::server_config(identity.cert_der, identity.key_der)?,
                fingerprint: identity.fingerprint,
            })
        }
    }
}

/// PEM-цепочка и ключ (PKCS#8/PKCS#1/SEC1) -> конфигурация rustls.
pub fn load_pem(cert_path: &Path, key_path: &Path) -> Result<TlsMaterial> {
    let chain = CertificateDer::pem_file_iter(cert_path)
        .with_context(|| format!("не удалось открыть сертификат {}", cert_path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("не удалось разобрать сертификат {}", cert_path.display()))?;
    let Some(leaf) = chain.first() else {
        bail!("в {} нет сертификатов", cert_path.display());
    };
    let fingerprint = cert::cert_spki_sha256_hex(leaf.as_ref())
        .with_context(|| format!("не удалось разобрать сертификат {}", cert_path.display()))?;
    let key = PrivateKeyDer::from_pem_file(key_path)
        .with_context(|| format!("не удалось прочитать ключ {}", key_path.display()))?;
    Ok(TlsMaterial {
        config: tls::server_config_chain(chain, key)?,
        fingerprint,
    })
}

/// Читает каталог веб-клиента целиком в память (пути с `/`). Симлинки не
/// разыменовываются (ни файлы, ни каталоги), `..` невозможен: имена берутся из
/// `read_dir`. Результат «утекает» в `'static` -- загрузка один раз за процесс.
pub fn load_web_dir(root: &Path) -> Result<&'static [(&'static str, &'static [u8])]> {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    walk(root, "", 0, &mut files).with_context(|| {
        format!(
            "не удалось прочитать каталог веб-клиента {}",
            root.display()
        )
    })?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let leaked: Vec<(&'static str, &'static [u8])> = files
        .into_iter()
        .map(|(name, body)| {
            let name: &'static str = Box::leak(name.into_boxed_str());
            let body: &'static [u8] = Box::leak(body.into_boxed_slice());
            (name, body)
        })
        .collect();
    Ok(Box::leak(leaked.into_boxed_slice()))
}

fn walk(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
    if depth > WEB_DIR_MAX_DEPTH {
        bail!("слишком глубокая вложенность в {}", dir.display());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            tracing::warn!(
                "web dir: пропущен файл с не-UTF-8 именем в {}",
                dir.display()
            );
            continue;
        };
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let kind = std::fs::symlink_metadata(&path)?.file_type();
        if kind.is_symlink() {
            tracing::warn!("web dir: симлинк пропущен: {}", path.display());
        } else if kind.is_dir() {
            walk(&path, &rel, depth + 1, out)?;
        } else if kind.is_file() {
            out.push((rel, std::fs::read(&path)?));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rcdesk-https-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn public_names_parse_dns_ip_spaces_and_empty() {
        assert_eq!(parse_public_names(""), Vec::<String>::new());
        assert_eq!(parse_public_names(" , ,"), Vec::<String>::new());
        assert_eq!(
            parse_public_names(" rc.corp.local , 10.0.0.5,,fd00::1 ,RC.corp.local"),
            vec!["rc.corp.local", "10.0.0.5", "fd00::1"]
        );
    }

    #[test]
    fn https_is_off_without_port() {
        let got = HttpsSettings::from_vars(vars(&[]), Path::new("/data/rcdesk.db"), None).unwrap();
        assert_eq!(got, None);
        let got = HttpsSettings::from_vars(
            vars(&[("RCDESK_HTTPS_PORT", "  ")]),
            Path::new("/data/rcdesk.db"),
            None,
        )
        .unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn bad_port_is_an_error() {
        let err = HttpsSettings::from_vars(
            vars(&[("RCDESK_HTTPS_PORT", "https")]),
            Path::new("db"),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("RCDESK_HTTPS_PORT"), "{err}");
    }

    #[test]
    fn only_one_of_cert_and_key_is_refused() {
        for pair in [("RCDESK_TLS_CERT", "/c.pem"), ("RCDESK_TLS_KEY", "/k.pem")] {
            let err = HttpsSettings::from_vars(
                vars(&[("RCDESK_HTTPS_PORT", "8443"), pair]),
                Path::new("/data/rcdesk.db"),
                None,
            )
            .unwrap_err();
            assert!(err.to_string().contains("RCDESK_TLS_CERT"), "{err}");
        }
    }

    #[test]
    fn self_signed_defaults_next_to_the_database() {
        let got = HttpsSettings::from_vars(
            vars(&[("RCDESK_HTTPS_PORT", "8443"), ("RCDESK_WEB_DIR", "/web")]),
            Path::new("/data/rcdesk.db"),
            Some("srv1".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.port, 8443);
        assert_eq!(got.web_dir, Some(PathBuf::from("/web")));
        assert_eq!(
            got.tls,
            TlsSource::SelfSigned {
                dir: PathBuf::from("/data/tls"),
                names: vec!["srv1".into()],
            }
        );
        let got = HttpsSettings::from_vars(
            vars(&[
                ("RCDESK_HTTPS_PORT", "8443"),
                ("RCDESK_PUBLIC_NAMES", "a.local, 10.1.1.1"),
            ]),
            Path::new("rcdesk.db"),
            Some("srv1".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            got.tls,
            TlsSource::SelfSigned {
                dir: PathBuf::from("./tls"),
                names: vec!["a.local".into(), "10.1.1.1".into()],
            }
        );
    }

    #[test]
    fn pem_pair_is_loaded_and_fingerprint_matches_the_key() {
        let dir = temp_dir("pem");
        let key = cert::KeyPair::generate().unwrap();
        let der = cert::generate_cert_for_names(&key, vec!["rc.local".into()]).unwrap();
        let cert_pem = pem_of("CERTIFICATE", &der);
        std::fs::write(dir.join("c.pem"), cert_pem).unwrap();
        std::fs::write(dir.join("k.pem"), key.serialize_pem()).unwrap();
        let got = load_pem(&dir.join("c.pem"), &dir.join("k.pem")).unwrap();
        assert_eq!(got.fingerprint, cert::key_fingerprint(&key));
        // Пустой файл и чужой ключ -- отказ.
        std::fs::write(dir.join("empty.pem"), "").unwrap();
        assert!(load_pem(&dir.join("empty.pem"), &dir.join("k.pem")).is_err());
        let other = cert::KeyPair::generate().unwrap();
        std::fs::write(dir.join("o.pem"), other.serialize_pem()).unwrap();
        assert!(load_pem(&dir.join("c.pem"), &dir.join("o.pem")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PEM-обёртка base64 (в тесте: без нового крейта -- через `base64` сервера).
    fn pem_of(label: &str, der: &[u8]) -> String {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(der);
        let mut out = format!("-----BEGIN {label}-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push('\n');
        }
        out.push_str(&format!("-----END {label}-----\n"));
        out
    }

    #[test]
    fn self_signed_is_created_once_and_names_change_reissues() {
        let dir = temp_dir("selfsigned").join("tls");
        let source = |names: &[&str]| TlsSource::SelfSigned {
            dir: dir.clone(),
            names: names.iter().map(|n| n.to_string()).collect(),
        };
        let first = load_tls(&source(&["rc.local", "10.0.0.5"])).unwrap();
        let cert_a = std::fs::read(dir.join(cert::CERT_FILE)).unwrap();
        let second = load_tls(&source(&["rc.local", "10.0.0.5"])).unwrap();
        let cert_b = std::fs::read(dir.join(cert::CERT_FILE)).unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(cert_a, cert_b, "сертификат не перевыпускается без причины");
        assert_eq!(
            cert::cert_spki_sha256_hex(&cert_a).as_deref(),
            Some(first.fingerprint.as_str())
        );
        assert!(cert_a.windows(8).any(|w| w == b"rc.local"));
        assert!(cert_a.windows(4).any(|w| w == [10, 0, 0, 5]), "IP в SAN");

        // Новые имена: тот же ключ (отпечаток), новый сертификат.
        let third = load_tls(&source(&["other.local"])).unwrap();
        let cert_c = std::fs::read(dir.join(cert::CERT_FILE)).unwrap();
        assert_eq!(third.fingerprint, first.fingerprint);
        assert_ne!(cert_c, cert_a);
        assert!(cert_c.windows(11).any(|w| w == b"other.local"));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn web_dir_is_read_recursively_with_slash_paths() {
        let dir = temp_dir("webdir");
        std::fs::create_dir_all(dir.join("assets/deep")).unwrap();
        std::fs::write(dir.join("index.html"), "<html>").unwrap();
        std::fs::write(dir.join("assets/a.js"), "js").unwrap();
        std::fs::write(dir.join("assets/deep/b.css"), "css").unwrap();
        let files = load_web_dir(&dir).unwrap();
        let names: Vec<&str> = files.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            vec!["assets/a.js", "assets/deep/b.css", "index.html"]
        );
        let asset = web::lookup(files, "/assets/deep/b.css").expect("asset");
        assert_eq!(asset.body, b"css");
        assert!(web::lookup(files, "/../etc/passwd").is_none());
        assert!(load_web_dir(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn web_dir_does_not_follow_symlinks() {
        let base = temp_dir("websym");
        let outside = base.join("outside");
        let root = base.join("root");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::fs::write(root.join("index.html"), "<html>").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link-dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link-file")).unwrap();
        let files = load_web_dir(&root).unwrap();
        let names: Vec<&str> = files.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, vec!["index.html"]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
