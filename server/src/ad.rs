//! Вход техподдержки доменной учёткой Active Directory (слайс AD, D94).
//!
//! Сервер сам пароль не хранит: `AdLogin` проверяется у каталога по LDAPS.
//! Модуль всегда содержит трейт [`Directory`], разбор конфигурации и чистую
//! нормализацию логина (чтобы сервер без фичи `ad`, например LAN-хаб, собирался
//! и тестировался так же); реализация на `ldap3` -- за `cfg(feature = "ad")`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Максимальная длина логина, в символах (длиннее -- отказ без обращения к AD).
pub const MAX_LOGIN_CHARS: usize = 256;
/// Максимальная длина пароля, в символах.
pub const MAX_PASSWORD_CHARS: usize = 1024;

/// Найденная и проверенная доменная учётка.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdUser {
    /// `objectGUID`: 16 байт в виде 32 hex-символов в нижнем регистре.
    pub guid: String,
    /// `sAMAccountName`.
    pub sam: String,
    /// `displayName`, если задано.
    pub display_name: Option<String>,
}

/// Отказ проверки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdError {
    /// Неверный пароль, учётка не найдена/отключена/не в группе техподдержки
    /// -- наружу всё одинаково.
    Rejected,
    /// Нет связи, таймаут, ошибка служебного bind: это не перебор пароля.
    Unavailable,
}

/// Результат проверки одной пары «логин, пароль».
pub type AdFuture<'a> = Pin<Box<dyn Future<Output = Result<AdUser, AdError>> + Send + 'a>>;

/// Результат перепроверки учётки по `guid`: `true` -- по-прежнему включена и
/// в группе техподдержки.
pub type AdCheckFuture<'a> = Pin<Box<dyn Future<Output = Result<bool, AdError>> + Send + 'a>>;

/// Каталог, который проверяет доменную учётку.
pub trait Directory: Send + Sync {
    fn authenticate<'a>(&'a self, login: &'a str, password: &'a str) -> AdFuture<'a>;

    /// Перепроверка уже вошедшей учётки служебным bind-ом, без пароля:
    /// `Ok(true)` -- включена и в группе, `Ok(false)` -- нет (отключена,
    /// убрана из группы, удалена), `Err(Unavailable)` -- каталог не ответил
    /// (связь, таймаут, служебный bind): это не повод отзывать доступ.
    fn still_allowed<'a>(&'a self, guid: &'a str) -> AdCheckFuture<'a>;
}

/// Каталог в состоянии сервера; `None` -- AD-режим выключен.
pub type SharedDirectory = Arc<dyn Directory>;

/// Предпроверка до обращения к каталогу: пустой пароль -- это анонимный bind
/// LDAP, «успешный» без проверки; слишком длинные значения не пускаем к AD.
/// Возвращает логин без пробелов по краям.
pub fn precheck<'a>(login: &'a str, password: &str) -> Result<&'a str, AdError> {
    let login = login.trim();
    if login.is_empty()
        || password.is_empty()
        || login.chars().count() > MAX_LOGIN_CHARS
        || password.chars().count() > MAX_PASSWORD_CHARS
    {
        return Err(AdError::Rejected);
    }
    Ok(login)
}

/// Фильтр LDAP по введённому логину: `ДОМЕН\user` -> `sAMAccountName=user`,
/// `user@domain` -> `userPrincipalName` как введён или `sAMAccountName` до `@`,
/// иначе `sAMAccountName=<логин>`. Всё экранировано. `None` -- логин пустой
/// после разбора.
pub fn login_filter(login: &str) -> Option<String> {
    let esc = |s: &str| ldap_escape_str(s);
    if let Some((_domain, sam)) = login.split_once('\\') {
        if sam.is_empty() || sam.contains('\\') {
            return None;
        }
        return Some(format!("(sAMAccountName={})", esc(sam)));
    }
    if let Some((sam, domain)) = login.split_once('@') {
        if sam.is_empty() || domain.is_empty() {
            return None;
        }
        return Some(format!(
            "(|(userPrincipalName={})(sAMAccountName={}))",
            esc(login),
            esc(sam)
        ));
    }
    Some(format!("(sAMAccountName={})", esc(login)))
}

/// Полный фильтр поиска: человек, не отключён, входит в группу (с учётом
/// вложенных, `LDAP_MATCHING_RULE_IN_CHAIN`).
pub fn search_filter(login: &str, group_dn: &str) -> Option<String> {
    let by_login = login_filter(login)?;
    Some(format!(
        "(&(objectCategory=person){by_login}(!(userAccountControl:1.2.840.113556.1.4.803:=2))(memberOf:1.2.840.113556.1.4.1941:={}))",
        ldap_escape_str(group_dn)
    ))
}

/// Фильтр перепроверки по `objectGUID`: 32 hex-символа -> 16 байт в виде
/// `\xx` (RFC 4515), не отключён, входит в группу (с вложенными). `None` --
/// `guid` не 32 hex-символа.
pub fn guid_filter(guid: &str, group_dn: &str) -> Option<String> {
    if guid.len() != 32 || !guid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut escaped = String::with_capacity(48);
    for pair in guid.as_bytes().chunks(2) {
        escaped.push('\\');
        escaped.push(char::from(pair[0].to_ascii_lowercase()));
        escaped.push(char::from(pair[1].to_ascii_lowercase()));
    }
    Some(format!(
        "(&(objectGUID={escaped})(!(userAccountControl:1.2.840.113556.1.4.803:=2))(memberOf:1.2.840.113556.1.4.1941:={}))",
        ldap_escape_str(group_dn)
    ))
}

/// Экранирование значения фильтра по RFC 4515 (`\ * ( )` и NUL).
fn ldap_escape_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\5c"),
            '*' => out.push_str("\\2a"),
            '(' => out.push_str("\\28"),
            ')' => out.push_str("\\29"),
            '\0' => out.push_str("\\00"),
            other => out.push(other),
        }
    }
    out
}

/// Настройки AD из окружения.
#[derive(Clone, PartialEq, Eq)]
pub struct AdConfig {
    pub url: String,
    pub base_dn: String,
    pub group_dn: String,
    pub bind_dn: String,
    pub bind_password: String,
    pub ca_file: Option<String>,
}

// Пароль служебной учётки не должен попасть в лог через `{:?}`.
impl std::fmt::Debug for AdConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdConfig")
            .field("url", &self.url)
            .field("base_dn", &self.base_dn)
            .field("group_dn", &self.group_dn)
            .field("bind_dn", &self.bind_dn)
            .field("bind_password", &"<скрыт>")
            .field("ca_file", &self.ca_file)
            .finish()
    }
}

impl AdConfig {
    /// Разбирает настройки через `get` (в проде -- `std::env::var`). AD-режим
    /// включён тогда и только тогда, когда задан `RCDESK_AD_URL`: `Ok(None)`
    /// без него; с ним все четыре обязательные переменные должны быть заданы,
    /// а схема -- `ldaps://` (пароли открытым текстом не шлём).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Self>> {
        let non_empty = |name: &str| {
            get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(url) = non_empty("RCDESK_AD_URL") else {
            return Ok(None);
        };
        let required = |name: &str| {
            non_empty(name).ok_or_else(|| {
                anyhow::anyhow!("задан RCDESK_AD_URL, но не задан обязательный {name}")
            })
        };
        if !url.to_ascii_lowercase().starts_with("ldaps://") {
            anyhow::bail!(
                "RCDESK_AD_URL должен начинаться с ldaps:// (пароли не передаются открытым текстом)"
            );
        }
        let base_dn = required("RCDESK_AD_BASE_DN")?;
        let group_dn = required("RCDESK_AD_GROUP_DN")?;
        let bind_dn = required("RCDESK_AD_BIND_DN")?;
        // Пароль не обрезаем: пробелы по краям могут быть его частью.
        let bind_password = get("RCDESK_AD_BIND_PASSWORD")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "задан RCDESK_AD_URL, но не задан обязательный RCDESK_AD_BIND_PASSWORD"
                )
            })?;
        Ok(Some(Self {
            url,
            base_dn,
            group_dn,
            bind_dn,
            bind_password,
            ca_file: non_empty("RCDESK_AD_CA_FILE"),
        }))
    }
}

/// Каталог из окружения процесса: `Ok(None)`, если AD-режим не включён.
pub fn directory_from_env() -> anyhow::Result<Option<SharedDirectory>> {
    let Some(config) = AdConfig::from_lookup(|name| std::env::var(name).ok())? else {
        return Ok(None);
    };
    #[cfg(feature = "ad")]
    {
        let directory: SharedDirectory = Arc::new(ldap::LdapDirectory::new(config)?);
        Ok(Some(directory))
    }
    #[cfg(not(feature = "ad"))]
    {
        let _ = config;
        anyhow::bail!("задан RCDESK_AD_URL, но сервер собран без фичи ad")
    }
}

/// `RCDESK_AD_CONFIRM` ("1"/"true" -- вкл), AD-4: окно подтверждения на ПК.
/// Действует только в AD-режиме (`ad_mode`); без него флаг игнорируется с
/// предупреждением.
pub fn confirm_from_env(ad_mode: bool) -> bool {
    confirm_from_value(std::env::var("RCDESK_AD_CONFIRM").ok().as_deref(), ad_mode)
}

fn confirm_from_value(value: Option<&str>, ad_mode: bool) -> bool {
    let Some(value) = value else {
        return false;
    };
    let on = matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true");
    if on && !ad_mode {
        tracing::warn!("RCDESK_AD_CONFIRM задан без AD-режима (RCDESK_AD_URL): игнорируется");
        return false;
    }
    on
}

#[cfg(feature = "ad")]
pub use ldap::LdapDirectory;

#[cfg(feature = "ad")]
mod ldap {
    use std::sync::Arc;
    use std::time::Duration;

    use ldap3::{Ldap, LdapConnAsync, LdapConnSettings, Scope, SearchEntry};
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;

    use super::{
        guid_filter, precheck, search_filter, AdCheckFuture, AdConfig, AdError, AdFuture, AdUser,
        Directory,
    };

    /// Срок установки соединения (TCP + TLS).
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
    /// Общий срок одной проверки (два соединения, bind, поиск, bind).
    const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

    /// LDAPS-каталог: новое соединение на каждую проверку.
    pub struct LdapDirectory {
        config: AdConfig,
        /// Свои корни из `RCDESK_AD_CA_FILE`; `None` -- умолчание ldap3
        /// (системное хранилище).
        tls: Option<Arc<rustls::ClientConfig>>,
    }

    impl LdapDirectory {
        /// Читает CA из файла (если задан) и готовит TLS-настройки.
        pub fn new(config: AdConfig) -> anyhow::Result<Self> {
            let tls = match &config.ca_file {
                Some(path) => Some(tls_config_from_pem_file(path)?),
                None => None,
            };
            Ok(Self { config, tls })
        }

        /// Тест: свой CA как DER-сертификаты в PEM-тексте.
        pub fn with_ca_pem(config: AdConfig, pem: &[u8]) -> anyhow::Result<Self> {
            Ok(Self {
                config,
                tls: Some(tls_config_from_pem(pem)?),
            })
        }

        async fn connect(&self) -> Result<Ldap, AdError> {
            let mut settings = LdapConnSettings::new().set_conn_timeout(CONNECT_TIMEOUT);
            if let Some(tls) = &self.tls {
                settings = settings.set_config(tls.clone());
            }
            let (conn, ldap) = LdapConnAsync::with_settings(settings, &self.config.url)
                .await
                .map_err(|err| {
                    tracing::warn!(%err, "AD: connection failed");
                    AdError::Unavailable
                })?;
            tokio::spawn(async move {
                if let Err(err) = conn.drive().await {
                    tracing::debug!(%err, "AD: connection driver ended with error");
                }
            });
            Ok(ldap)
        }

        /// Служебная учётка находит пользователя; `(dn, AdUser)`.
        async fn find_user(&self, login: &str) -> Result<(String, AdUser), AdError> {
            let Some(filter) = search_filter(login, &self.config.group_dn) else {
                return Err(AdError::Rejected);
            };
            let mut ldap = self.connect().await?;
            let found = self.search_with_service_account(&mut ldap, &filter).await;
            let _ = ldap.unbind().await;
            found
        }

        /// Bind служебной учёткой; любой сбой -- `Unavailable`.
        async fn service_bind(&self, ldap: &mut Ldap) -> Result<(), AdError> {
            let bound = ldap
                .simple_bind(&self.config.bind_dn, &self.config.bind_password)
                .await
                .map_err(|err| {
                    tracing::warn!(%err, "AD: service bind failed");
                    AdError::Unavailable
                })?;
            if bound.rc != 0 {
                tracing::warn!(rc = bound.rc, "AD: service bind rejected");
                return Err(AdError::Unavailable);
            }
            Ok(())
        }

        async fn search_with_service_account(
            &self,
            ldap: &mut Ldap,
            filter: &str,
        ) -> Result<(String, AdUser), AdError> {
            self.service_bind(ldap).await?;
            let (entries, _) = ldap
                .search(
                    &self.config.base_dn,
                    Scope::Subtree,
                    filter,
                    vec!["objectGUID", "sAMAccountName", "displayName"],
                )
                .await
                .and_then(|result| result.success())
                .map_err(|err| {
                    tracing::warn!(%err, "AD: search failed");
                    AdError::Unavailable
                })?;
            let [entry] = <[_; 1]>::try_from(entries).map_err(|_| AdError::Rejected)?;
            let entry = SearchEntry::construct(entry);
            let guid = entry
                .bin_attrs
                .get("objectGUID")
                .and_then(|values| values.first())
                .filter(|bytes| bytes.len() == 16)
                .map(|bytes| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
                .ok_or_else(|| {
                    tracing::warn!("AD: entry without a valid objectGUID");
                    AdError::Unavailable
                })?;
            let first = |name: &str| {
                entry
                    .attrs
                    .get(name)
                    .and_then(|values| values.first())
                    .cloned()
            };
            let Some(sam) = first("sAMAccountName") else {
                return Err(AdError::Rejected);
            };
            Ok((
                entry.dn.clone(),
                AdUser {
                    guid,
                    sam,
                    display_name: first("displayName"),
                },
            ))
        }

        /// Второе соединение: bind найденным DN с паролем пользователя.
        async fn verify_password(&self, dn: &str, password: &str) -> Result<(), AdError> {
            let mut ldap = self.connect().await?;
            let bound = ldap.simple_bind(dn, password).await.map_err(|err| {
                tracing::warn!(%err, "AD: user bind failed");
                AdError::Unavailable
            });
            let _ = ldap.unbind().await;
            match bound?.rc {
                0 => Ok(()),
                49 => Err(AdError::Rejected),
                rc => {
                    tracing::warn!(rc, "AD: user bind returned an unexpected code");
                    Err(AdError::Unavailable)
                }
            }
        }

        /// Служебный поиск по `objectGUID` (фильтр -- `guid_filter`).
        async fn check_guid(&self, guid: &str) -> Result<bool, AdError> {
            let Some(filter) = guid_filter(guid, &self.config.group_dn) else {
                // В `ad_users` такого guid быть не может: войти с ним нельзя.
                tracing::warn!("AD: malformed objectGUID in recheck");
                return Ok(false);
            };
            let mut ldap = self.connect().await?;
            let found = self.count_with_service_account(&mut ldap, &filter).await;
            let _ = ldap.unbind().await;
            found.map(|count| count > 0)
        }

        async fn count_with_service_account(
            &self,
            ldap: &mut Ldap,
            filter: &str,
        ) -> Result<usize, AdError> {
            self.service_bind(ldap).await?;
            let (entries, _) = ldap
                .search(&self.config.base_dn, Scope::Subtree, filter, vec!["1.1"])
                .await
                .and_then(|result| result.success())
                .map_err(|err| {
                    tracing::warn!(%err, "AD: recheck search failed");
                    AdError::Unavailable
                })?;
            Ok(entries.len())
        }

        /// Тест: `objectGUID` (hex) по `sAMAccountName` без фильтров
        /// включённости и группы -- чтобы проверить отрицательные случаи.
        #[cfg(test)]
        pub(crate) async fn guid_of_sam(&self, sam: &str) -> Option<String> {
            let mut ldap = self.connect().await.ok()?;
            self.service_bind(&mut ldap).await.ok()?;
            let filter = format!("(&(objectCategory=person)(sAMAccountName={sam}))");
            let (entries, _) = ldap
                .search(
                    &self.config.base_dn,
                    Scope::Subtree,
                    &filter,
                    vec!["objectGUID"],
                )
                .await
                .ok()?
                .success()
                .ok()?;
            let _ = ldap.unbind().await;
            let entry = SearchEntry::construct(entries.into_iter().next()?);
            let bytes = entry.bin_attrs.get("objectGUID")?.first()?.clone();
            Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
        }

        async fn check(&self, login: &str, password: &str) -> Result<AdUser, AdError> {
            let login = precheck(login, password)?;
            let (dn, user) = self.find_user(login).await?;
            self.verify_password(&dn, password).await?;
            Ok(user)
        }
    }

    impl Directory for LdapDirectory {
        fn authenticate<'a>(&'a self, login: &'a str, password: &'a str) -> AdFuture<'a> {
            Box::pin(async move {
                match tokio::time::timeout(CHECK_TIMEOUT, self.check(login, password)).await {
                    Ok(result) => result,
                    Err(_) => {
                        tracing::warn!("AD: check timed out");
                        Err(AdError::Unavailable)
                    }
                }
            })
        }

        fn still_allowed<'a>(&'a self, guid: &'a str) -> AdCheckFuture<'a> {
            Box::pin(async move {
                match tokio::time::timeout(CHECK_TIMEOUT, self.check_guid(guid)).await {
                    Ok(result) => result,
                    Err(_) => {
                        tracing::warn!("AD: recheck timed out");
                        Err(AdError::Unavailable)
                    }
                }
            })
        }
    }

    fn tls_config_from_pem_file(path: &str) -> anyhow::Result<Arc<rustls::ClientConfig>> {
        let pem = std::fs::read(path).map_err(|err| {
            anyhow::anyhow!("не удалось прочитать RCDESK_AD_CA_FILE {path}: {err}")
        })?;
        tls_config_from_pem(&pem).map_err(|err| anyhow::anyhow!("RCDESK_AD_CA_FILE {path}: {err}"))
    }

    fn tls_config_from_pem(pem: &[u8]) -> anyhow::Result<Arc<rustls::ClientConfig>> {
        let mut roots = rustls::RootCertStore::empty();
        let mut count = 0;
        for cert in CertificateDer::pem_slice_iter(pem) {
            let cert = cert.map_err(|err| anyhow::anyhow!("не PEM-сертификат: {err}"))?;
            roots
                .add(cert)
                .map_err(|err| anyhow::anyhow!("сертификат не принят: {err}"))?;
            count += 1;
        }
        if count == 0 {
            anyhow::bail!("в файле нет ни одного сертификата");
        }
        // Провайдер задан явно: в общей сборке workspace могут быть включены и
        // ring, и aws-lc-rs, тогда `ClientConfig::builder()` паникует.
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|err| anyhow::anyhow!("версии TLS: {err}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Arc::new(config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_filter_handles_three_forms() {
        assert_eq!(
            login_filter("support1").as_deref(),
            Some("(sAMAccountName=support1)")
        );
        assert_eq!(
            login_filter("TESTRC\\support1").as_deref(),
            Some("(sAMAccountName=support1)")
        );
        assert_eq!(
            login_filter("support1@test.rcdesk.lan").as_deref(),
            Some("(|(userPrincipalName=support1@test.rcdesk.lan)(sAMAccountName=support1))")
        );
    }

    #[test]
    fn login_filter_escapes_specials_and_rejects_empty_parts() {
        assert_eq!(login_filter("*").as_deref(), Some("(sAMAccountName=\\2a)"));
        assert_eq!(
            login_filter("a)(uid=*").as_deref(),
            Some("(sAMAccountName=a\\29\\28uid=\\2a)")
        );
        assert_eq!(
            login_filter("D\\a(b").as_deref(),
            Some("(sAMAccountName=a\\28b)")
        );
        assert_eq!(
            login_filter("a*@x)").as_deref(),
            Some("(|(userPrincipalName=a\\2a@x\\29)(sAMAccountName=a\\2a))")
        );
        assert_eq!(login_filter("DOM\\"), None);
        assert_eq!(login_filter("@dom"), None);
        assert_eq!(login_filter("user@"), None);
        assert_eq!(login_filter("a\\b\\c"), None);
    }

    #[test]
    fn search_filter_wraps_login_and_group() {
        let filter = search_filter("u", "CN=g,DC=x").expect("filter");
        assert_eq!(
            filter,
            "(&(objectCategory=person)(sAMAccountName=u)(!(userAccountControl:1.2.840.113556.1.4.803:=2))(memberOf:1.2.840.113556.1.4.1941:=CN=g,DC=x))"
        );
    }

    #[test]
    fn guid_filter_escapes_sixteen_bytes_and_rejects_garbage() {
        let filter = guid_filter("00112233445566778899AABBccddeeff", "CN=g,DC=x").expect("filter");
        assert_eq!(
            filter,
            "(&(objectGUID=\\00\\11\\22\\33\\44\\55\\66\\77\\88\\99\\aa\\bb\\cc\\dd\\ee\\ff)(!(userAccountControl:1.2.840.113556.1.4.803:=2))(memberOf:1.2.840.113556.1.4.1941:=CN=g,DC=x))"
        );
        assert_eq!(guid_filter("", "g"), None);
        assert_eq!(guid_filter(&"a".repeat(31), "g"), None);
        assert_eq!(guid_filter(&"a".repeat(33), "g"), None);
        assert_eq!(guid_filter(&format!("{}*)", "a".repeat(30)), "g"), None);
        let escaped = guid_filter(&"a".repeat(32), "CN=a)(b,DC=x").expect("filter");
        assert!(escaped.ends_with("=CN=a\\29\\28b,DC=x))"), "{escaped}");
    }

    #[test]
    fn precheck_rejects_empty_and_too_long() {
        assert_eq!(precheck("u", "p"), Ok("u"));
        assert_eq!(precheck("  u ", "p"), Ok("u"));
        assert_eq!(precheck("", "p"), Err(AdError::Rejected));
        assert_eq!(precheck("   ", "p"), Err(AdError::Rejected));
        assert_eq!(precheck("u", ""), Err(AdError::Rejected));
        assert_eq!(
            precheck(&"a".repeat(MAX_LOGIN_CHARS + 1), "p"),
            Err(AdError::Rejected)
        );
        assert!(precheck(&"я".repeat(MAX_LOGIN_CHARS), "p").is_ok());
        assert_eq!(
            precheck("u", &"p".repeat(MAX_PASSWORD_CHARS + 1)),
            Err(AdError::Rejected)
        );
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    const FULL: &[(&str, &str)] = &[
        ("RCDESK_AD_URL", "ldaps://dc1.corp.local:636"),
        ("RCDESK_AD_BASE_DN", "DC=corp,DC=local"),
        ("RCDESK_AD_GROUP_DN", "CN=support,DC=corp,DC=local"),
        ("RCDESK_AD_BIND_DN", "svc@corp.local"),
        ("RCDESK_AD_BIND_PASSWORD", "s3cret"),
    ];

    #[test]
    fn config_is_off_without_url_and_complete_with_it() {
        assert_eq!(AdConfig::from_lookup(env(&[])).expect("ok"), None);
        let config = AdConfig::from_lookup(env(FULL)).expect("ok").expect("on");
        assert_eq!(config.url, "ldaps://dc1.corp.local:636");
        assert_eq!(config.ca_file, None);
        assert!(!format!("{config:?}").contains("s3cret"));
    }

    #[test]
    fn config_rejects_missing_required_and_non_ldaps() {
        for skip in [
            "RCDESK_AD_BASE_DN",
            "RCDESK_AD_GROUP_DN",
            "RCDESK_AD_BIND_DN",
            "RCDESK_AD_BIND_PASSWORD",
        ] {
            let pairs: Vec<_> = FULL.iter().copied().filter(|(k, _)| *k != skip).collect();
            let err = AdConfig::from_lookup(env(&pairs)).expect_err("must fail");
            assert!(err.to_string().contains(skip), "{err}");
        }
        let mut plain: Vec<_> = FULL.to_vec();
        plain[0] = ("RCDESK_AD_URL", "ldap://dc1.corp.local");
        let err = AdConfig::from_lookup(env(&plain)).expect_err("must fail");
        assert!(err.to_string().contains("ldaps://"), "{err}");
        let mut blank: Vec<_> = FULL.to_vec();
        blank[2] = ("RCDESK_AD_GROUP_DN", "  ");
        assert!(AdConfig::from_lookup(env(&blank)).is_err());
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    /// Фейковый каталог для тестов обработчика: считает вызовы.
    pub(crate) struct FakeDirectory {
        pub calls: std::sync::atomic::AtomicUsize,
        pub result: std::sync::Mutex<Result<AdUser, AdError>>,
        /// Ответы перепроверки по guid; нет записи -- `Ok(true)`.
        pub still: std::sync::Mutex<std::collections::HashMap<String, Result<bool, AdError>>>,
        /// guid, по которым спрашивали перепроверку, по порядку.
        pub still_calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeDirectory {
        pub(crate) fn new(result: Result<AdUser, AdError>) -> Arc<Self> {
            Arc::new(Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                result: std::sync::Mutex::new(result),
                still: std::sync::Mutex::new(std::collections::HashMap::new()),
                still_calls: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    impl Directory for FakeDirectory {
        fn authenticate<'a>(&'a self, _login: &'a str, _password: &'a str) -> AdFuture<'a> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let result = self.result.lock().expect("fake mutex").clone();
            Box::pin(async move { result })
        }

        fn still_allowed<'a>(&'a self, guid: &'a str) -> AdCheckFuture<'a> {
            self.still_calls
                .lock()
                .expect("fake mutex")
                .push(guid.to_string());
            let result = self
                .still
                .lock()
                .expect("fake mutex")
                .get(guid)
                .cloned()
                .unwrap_or(Ok(true));
            Box::pin(async move { result })
        }
    }
}

/// Тесты против настоящего LDAP (`infra/ad-test`): `cargo test -p rcdesk-server
/// --features ad -- --ignored ad_live`, CA -- в `RCDESK_AD_TEST_CA`.
#[cfg(all(test, feature = "ad"))]
mod live_tests {
    use super::*;

    fn directory() -> LdapDirectory {
        let ca = std::env::var("RCDESK_AD_TEST_CA").expect("RCDESK_AD_TEST_CA: путь к ca2.pem");
        let pem = std::fs::read(ca).expect("read CA");
        let config = AdConfig {
            url: "ldaps://127.0.0.1:1636".to_string(),
            base_dn: "DC=test,DC=rcdesk,DC=lan".to_string(),
            group_dn: "CN=rcdesk-support,CN=Users,DC=test,DC=rcdesk,DC=lan".to_string(),
            bind_dn: "svc-rcdesk@test.rcdesk.lan".to_string(),
            bind_password: "Svc-R3ad!pass".to_string(),
            ca_file: None,
        };
        LdapDirectory::with_ca_pem(config, &pem).expect("directory")
    }

    #[tokio::test]
    #[ignore = "нужен контейнер rcdesk-ad из infra/ad-test"]
    async fn ad_live_eight_cases() {
        let dir = directory();
        let ok = dir
            .authenticate("support1", "Supp0rt-1!pass")
            .await
            .expect("support1 ok");
        assert_eq!(ok.sam, "support1");
        assert_eq!(ok.display_name.as_deref(), Some("Иван Петров"));
        assert_eq!(ok.guid.len(), 32);
        assert!(ok
            .guid
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

        let wrong = dir.authenticate("support1", "wrong").await;
        assert_eq!(wrong, Err(AdError::Rejected), "неверный пароль");
        let disabled = dir.authenticate("support2", "Supp0rt-2!pass").await;
        assert_eq!(disabled, Err(AdError::Rejected), "отключён");
        let outside = dir.authenticate("user1", "Us3r-1!pass").await;
        assert_eq!(outside, Err(AdError::Rejected), "не в группе");
        let nested = dir
            .authenticate("support3", "Supp0rt-3!pass")
            .await
            .expect("вложенная группа");
        assert_eq!(nested.sam, "support3");
        let domain = dir
            .authenticate("TESTRC\\support1", "Supp0rt-1!pass")
            .await
            .expect("ДОМЕН\\user");
        assert_eq!(domain.guid, ok.guid);
        let upn = dir
            .authenticate("support1@test.rcdesk.lan", "Supp0rt-1!pass")
            .await
            .expect("UPN");
        assert_eq!(upn.guid, ok.guid);
        let star = dir.authenticate("*", "Supp0rt-1!pass").await;
        assert_eq!(star, Err(AdError::Rejected), "подстановка");
    }

    #[tokio::test]
    #[ignore = "нужен контейнер rcdesk-ad из infra/ad-test"]
    async fn ad_live_still_allowed() {
        let dir = directory();
        let support1 = dir
            .authenticate("support1", "Supp0rt-1!pass")
            .await
            .expect("support1");
        let support3 = dir
            .authenticate("support3", "Supp0rt-3!pass")
            .await
            .expect("support3");
        assert_eq!(dir.still_allowed(&support1.guid).await, Ok(true));
        assert_eq!(
            dir.still_allowed(&support3.guid).await,
            Ok(true),
            "вложенная группа"
        );
        // Отключённого и не члена группы `authenticate` не отдаёт: guid --
        // служебным поиском без фильтров включённости и группы.
        let support2 = dir.guid_of_sam("support2").await.expect("guid support2");
        assert_eq!(dir.still_allowed(&support2).await, Ok(false), "отключён");
        let user1 = dir.guid_of_sam("user1").await.expect("guid user1");
        assert_eq!(dir.still_allowed(&user1).await, Ok(false), "не в группе");
        let missing = "00".repeat(16);
        assert_eq!(dir.still_allowed(&missing).await, Ok(false), "нет такого");
        assert_eq!(dir.still_allowed("zz").await, Ok(false), "мусорный guid");
    }
}

#[cfg(test)]
mod confirm_tests {
    use super::confirm_from_value;

    #[test]
    fn confirm_flag_is_on_only_for_1_or_true_in_ad_mode() {
        assert!(confirm_from_value(Some("1"), true));
        assert!(confirm_from_value(Some("true"), true));
        assert!(confirm_from_value(Some("TRUE"), true));
        assert!(!confirm_from_value(Some("0"), true));
        assert!(!confirm_from_value(Some("yes"), true));
        assert!(!confirm_from_value(None, true));
    }

    #[test]
    fn confirm_flag_is_ignored_without_ad_mode() {
        assert!(!confirm_from_value(Some("1"), false));
    }
}
