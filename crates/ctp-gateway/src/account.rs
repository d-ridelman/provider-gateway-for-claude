//! Вход в провайдера через аккаунт (ADR-035): токен вместо ключа и его обновление.
//!
//! В Credential Manager лежит только [`Secret`] — refresh-токен или бессрочный токен.
//! Access-токен живёт в памяти и обновляется одним запросом на всех.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Credential Manager хранит пароль в UTF-16 и не больше 2560 байт.
pub const MAX_SECRET_CHARS: usize = 1280;

/// Обновлять, если до конца срока меньше этого.
const EARLY: Duration = Duration::from_secs(300);

/// Вид входа: от него адрес обновления токена и маршрут.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountKind {
    /// Sign in with ChatGPT для open-source приложений: Responses API на `api.openai.com`.
    ChatGpt,
    /// GitHub Copilot: токен GitHub, Claude — Anthropic Messages, остальные — chat completions.
    Copilot,
}

impl AccountKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "chatgpt" => Some(Self::ChatGpt),
            "copilot" => Some(Self::Copilot),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::Copilot => "copilot",
        }
    }

    /// Token endpoint: обмен кода при входе и refresh.
    pub fn token_url(self) -> &'static str {
        match self {
            Self::ChatGpt => "https://auth.openai.com/api/accounts/oauth/token",
            Self::Copilot => "https://github.com/login/oauth/access_token",
        }
    }

    /// Поля обмена кода и refresh сверх стандартных: SIWC просит `resource` в обоих
    /// (developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions).
    pub fn token_params(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::ChatGpt => &[("resource", "https://api.openai.com/v1")],
            Self::Copilot => &[],
        }
    }
}

/// Что лежит в Credential Manager под ID провайдера.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secret {
    /// Бессрочный токен (OAuth App GitHub без срока): идёт в запросы как есть.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<String>,
    /// `client_id`, которому выдан токен: refresh идёт с ним же.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
}

impl Secret {
    /// JSON для Credential Manager; длиннее предела — отказ, а не обрезанный токен.
    pub fn to_stored(&self) -> Result<String, String> {
        let text = serde_json::to_string(self).map_err(|exc| exc.to_string())?;
        if text.encode_utf16().count() > MAX_SECRET_CHARS {
            return Err(format!(
                "the sign-in token is longer than Credential Manager can keep ({MAX_SECRET_CHARS} characters)"
            ));
        }
        Ok(text)
    }

    pub fn from_stored(text: &str) -> Option<Self> {
        serde_json::from_str(text)
            .ok()
            .filter(|secret: &Self| secret.token.is_some() || secret.refresh.is_some())
    }
}

/// Ответ token endpoint: и при входе, и при refresh.
#[derive(Clone, Debug, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub scope: Option<String>,
}

/// Почему токена нет.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Вход отозван или истёк: помогает только новый вход.
    SignIn(String),
    /// Сеть или временный сбой провайдера: можно повторить.
    Network(String),
}

pub type Persist = Box<dyn Fn(&Secret) -> Result<(), String> + Send + Sync>;

struct Live {
    secret: Secret,
    access: Option<String>,
    expires: Option<Instant>,
    /// Вход больше не действует (отказ refresh); новый вход создаёт новый `Account`.
    dead: Option<String>,
}

pub struct Account {
    pub kind: AccountKind,
    token_url: String,
    live: tokio::sync::Mutex<Live>,
    /// Копия секрета для чтения без async: сохранение формы пишет её в Credential Manager.
    stored: Mutex<Secret>,
    persist: Mutex<Persist>,
    warning: Mutex<Option<String>>,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account").field("kind", &self.kind).finish()
    }
}

impl Account {
    /// Вход из Credential Manager: access будет получен первым запросом.
    pub fn new(kind: AccountKind, secret: Secret, persist: Persist) -> Self {
        Self {
            kind,
            token_url: kind.token_url().to_string(),
            stored: Mutex::new(secret.clone()),
            live: tokio::sync::Mutex::new(Live {
                secret,
                access: None,
                expires: None,
                dead: None,
            }),
            persist: Mutex::new(persist),
            warning: Mutex::new(None),
        }
    }

    /// Только что выполненный вход: access уже есть.
    pub fn signed_in(kind: AccountKind, secret: Secret, tokens: &Tokens, persist: Persist) -> Self {
        let account = Self::new(kind, secret, persist);
        if let Ok(mut live) = account.live.try_lock() {
            live.access = Some(tokens.access_token.clone());
            live.expires = expiry(tokens.expires_in);
        }
        account
    }

    /// Свой token endpoint (заглушка в тестах).
    pub fn with_token_url(mut self, url: impl Into<String>) -> Self {
        self.token_url = url.into();
        self
    }

    /// Куда писать обновлённый секрет: вход из формы получает своё место после сохранения.
    pub fn set_persist(&self, persist: Persist) {
        *self.persist.lock().unwrap_or_else(|e| e.into_inner()) = persist;
    }

    /// Обновлённый токен не записался: после перезапуска придётся войти заново.
    pub fn warning(&self) -> Option<String> {
        self.warning
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Секрет сейчас — с последним refresh-токеном.
    pub fn secret(&self) -> Secret {
        self.stored
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// «Выйти»: запросы через этот вход дальше получают отказ, не дожидаясь перезапуска шлюза.
    pub async fn sign_out(&self) {
        self.live.lock().await.dead = Some("signed out in Provider Gateway for Claude".into());
    }

    /// Действующий токен для запроса; истекает — обновляется (один refresh на всех).
    pub async fn bearer(&self) -> Result<String, Refused> {
        let mut live = self.live.lock().await;
        if let Some(why) = &live.dead {
            return Err(Refused::SignIn(why.clone()));
        }
        if let Some(token) = usable(&live) {
            return Ok(token);
        }
        self.refresh(&mut live).await
    }

    /// Провайдер отверг `used` (401): один refresh, если его ещё не сделал соседний запрос.
    pub async fn renew(&self, used: &str) -> Result<String, Refused> {
        let mut live = self.live.lock().await;
        if let Some(why) = &live.dead {
            return Err(Refused::SignIn(why.clone()));
        }
        if let Some(token) = usable(&live).filter(|token| token != used) {
            return Ok(token);
        }
        if live.secret.refresh.is_none() {
            let why = "the provider no longer accepts this sign-in".to_string();
            live.dead = Some(why.clone());
            return Err(Refused::SignIn(why));
        }
        live.access = None;
        self.refresh(&mut live).await
    }

    async fn refresh(&self, live: &mut Live) -> Result<String, Refused> {
        let Some(refresh) = live.secret.refresh.clone() else {
            return live
                .secret
                .token
                .clone()
                .ok_or_else(|| Refused::SignIn("not signed in".into()));
        };
        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh.clone()),
        ];
        if let Some(client) = &live.secret.client {
            form.push(("client_id", client.clone()));
        }
        for (name, value) in self.kind.token_params() {
            form.push((name, value.to_string()));
        }
        // Клиент на каждый refresh: прокси PGC мог смениться, пока живёт вход.
        let http = crate::proxy::apply(reqwest::Client::builder())
            .user_agent(crate::state::USER_AGENT)
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|exc| Refused::Network(exc.to_string()))?;
        let response = http
            .post(&self.token_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|exc| Refused::Network(format!("sign-in refresh: {exc}")))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let text = crate::error::without_secret(&text, &refresh);
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        // GitHub отвечает на отказ кодом 200 с полем `error`: смотрим и на тело.
        let tokens = serde_json::from_value::<Tokens>(value.clone())
            .ok()
            .filter(|_| status.is_success());
        let Some(tokens) = tokens else {
            if status.is_server_error() || status.as_u16() == 429 {
                return Err(Refused::Network(format!(
                    "sign-in refresh: HTTP {}",
                    status.as_u16()
                )));
            }
            let why = format!(
                "sign-in expired or revoked ({})",
                oauth_error(&value, status)
            );
            tracing::warn!(
                kind = self.kind.as_str(),
                status = status.as_u16(),
                "sign-in refresh refused"
            );
            live.dead = Some(why.clone());
            return Err(Refused::SignIn(why));
        };
        let mut secret = live.secret.clone();
        if let Some(next) = tokens.refresh_token.clone().filter(|t| !t.is_empty()) {
            secret.refresh = Some(next);
        }
        // Одноразовый refresh: новый пишется до первого запроса с новым access.
        if secret != live.secret {
            let saved = {
                let persist = self.persist.lock().unwrap_or_else(|e| e.into_inner());
                persist(&secret)
            };
            if let Err(exc) = saved {
                tracing::warn!(kind = self.kind.as_str(), error = %exc, "the refreshed sign-in was not saved");
                *self.warning.lock().unwrap_or_else(|e| e.into_inner()) = Some(exc);
            }
            *self.stored.lock().unwrap_or_else(|e| e.into_inner()) = secret.clone();
            live.secret = secret;
        }
        live.access = Some(tokens.access_token.clone());
        live.expires = expiry(tokens.expires_in);
        tracing::info!(kind = self.kind.as_str(), "sign-in token refreshed");
        Ok(tokens.access_token)
    }
}

fn expiry(seconds: Option<u64>) -> Option<Instant> {
    seconds.map(|s| Instant::now() + Duration::from_secs(s))
}

/// Токен, который ещё можно слать: бессрочный или access с запасом до конца срока.
fn usable(live: &Live) -> Option<String> {
    if live.secret.refresh.is_none() {
        return live.secret.token.clone();
    }
    let fresh = live
        .expires
        .is_none_or(|at| at.saturating_duration_since(Instant::now()) > EARLY);
    live.access.clone().filter(|_| fresh)
}

/// `error` и `error_description` OAuth, иначе статус.
fn oauth_error(value: &Value, status: reqwest::StatusCode) -> String {
    let code = value.get("error").and_then(|e| {
        e.as_str()
            .map(str::to_string)
            .or_else(|| e.get("code").and_then(Value::as_str).map(str::to_string))
    });
    let text = value
        .get("error_description")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/error/message").and_then(Value::as_str));
    match (code, text) {
        (Some(code), Some(text)) => format!("{code}: {text}"),
        (Some(code), None) => code,
        (None, Some(text)) => text.to_string(),
        (None, None) => format!("HTTP {}", status.as_u16()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    type Saved = Arc<Mutex<Vec<Secret>>>;

    fn saving(saved: &Saved) -> Persist {
        let saved = saved.clone();
        Box::new(move |secret| {
            saved.lock().unwrap().push(secret.clone());
            Ok(())
        })
    }

    fn secret(refresh: &str) -> Secret {
        Secret {
            refresh: Some(refresh.into()),
            client: Some("oaiapp_test".into()),
            token: None,
        }
    }

    async fn token_server(body: Value, status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn no_access_token_means_a_refresh_and_the_rotated_refresh_token_is_saved_first() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=r1"))
            .and(body_string_contains("client_id=oaiapp_test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a2", "refresh_token": "r2", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        let saved = Saved::default();
        let account = Account::new(AccountKind::ChatGpt, secret("r1"), saving(&saved))
            .with_token_url(format!("{}/token", server.uri()));
        assert_eq!(account.bearer().await, Ok("a2".into()));
        // Второй запрос — тот же access, без похода за новым.
        assert_eq!(account.bearer().await, Ok("a2".into()));
        assert_eq!(saved.lock().unwrap().as_slice(), [secret("r2")]);
        assert_eq!(account.secret(), secret("r2"));
        assert!(account.warning().is_none());
    }

    #[tokio::test]
    async fn an_access_token_close_to_expiry_is_refreshed_before_use() {
        let server = token_server(
            serde_json::json!({"access_token": "new", "expires_in": 3600}),
            200,
        )
        .await;
        let saved = Saved::default();
        let tokens = Tokens {
            access_token: "old".into(),
            refresh_token: None,
            expires_in: Some(60),
            scope: None,
        };
        let account =
            Account::signed_in(AccountKind::ChatGpt, secret("r1"), &tokens, saving(&saved))
                .with_token_url(format!("{}/token", server.uri()));
        assert_eq!(account.bearer().await, Ok("new".into()));
        // Refresh-токен не сменился — записывать нечего.
        assert!(saved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn parallel_requests_share_one_refresh() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"access_token": "a", "refresh_token": "r2", "expires_in": 3600}))
                    .set_delay(Duration::from_millis(100)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let saved = Saved::default();
        let account = Arc::new(
            Account::new(AccountKind::ChatGpt, secret("r1"), saving(&saved))
                .with_token_url(format!("{}/token", server.uri())),
        );
        let calls = (0..8).map(|_| {
            let account = account.clone();
            tokio::spawn(async move { account.bearer().await })
        });
        for call in calls {
            assert_eq!(call.await.unwrap(), Ok("a".into()));
        }
        assert_eq!(saved.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_refused_refresh_ends_the_sign_in_without_asking_again() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant", "error_description": "refresh token rt-secret-1 was revoked"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let account = Account::new(
            AccountKind::ChatGpt,
            secret("rt-secret-1"),
            Box::new(|_| Ok(())),
        )
        .with_token_url(format!("{}/token", server.uri()));
        let Err(Refused::SignIn(why)) = account.bearer().await else {
            panic!("expected a sign-in refusal");
        };
        assert!(why.contains("invalid_grant"), "{why}");
        // Сам токен в текст не попал.
        assert!(!why.contains("rt-secret-1"), "{why}");
        assert!(matches!(account.bearer().await, Err(Refused::SignIn(_))));
    }

    #[tokio::test]
    async fn github_refusal_in_a_200_body_is_a_refusal() {
        let server = token_server(
            serde_json::json!({"error": "bad_refresh_token", "error_description": "expired"}),
            200,
        )
        .await;
        let account = Account::new(AccountKind::Copilot, secret("r1"), Box::new(|_| Ok(())))
            .with_token_url(format!("{}/token", server.uri()));
        assert!(
            matches!(account.bearer().await, Err(Refused::SignIn(why)) if why.contains("bad_refresh_token"))
        );
    }

    #[tokio::test]
    async fn a_server_error_on_refresh_is_temporary() {
        let server = token_server(serde_json::json!({"error": "oops"}), 503).await;
        let account = Account::new(AccountKind::ChatGpt, secret("r1"), Box::new(|_| Ok(())))
            .with_token_url(format!("{}/token", server.uri()));
        assert!(matches!(account.bearer().await, Err(Refused::Network(_))));
        assert!(matches!(account.bearer().await, Err(Refused::Network(_))));
    }

    #[tokio::test]
    async fn a_failed_save_keeps_the_token_working_and_leaves_a_warning() {
        let server = token_server(
            serde_json::json!({"access_token": "a2", "refresh_token": "r2", "expires_in": 3600}),
            200,
        )
        .await;
        let account = Account::new(
            AccountKind::ChatGpt,
            secret("r1"),
            Box::new(|_| Err("Credential Manager: write failed".into())),
        )
        .with_token_url(format!("{}/token", server.uri()));
        assert_eq!(account.bearer().await, Ok("a2".into()));
        assert!(account.warning().unwrap().contains("write failed"));
    }

    #[tokio::test]
    async fn renew_after_401_refreshes_once_and_a_rejected_static_token_is_final() {
        let server = token_server(
            serde_json::json!({"access_token": "a3", "expires_in": 3600}),
            200,
        )
        .await;
        let tokens = Tokens {
            access_token: "a2".into(),
            refresh_token: None,
            expires_in: Some(3600),
            scope: None,
        };
        let account = Account::signed_in(
            AccountKind::ChatGpt,
            secret("r1"),
            &tokens,
            Box::new(|_| Ok(())),
        )
        .with_token_url(format!("{}/token", server.uri()));
        assert_eq!(account.renew("a2").await, Ok("a3".into()));
        // Соседний запрос с тем же старым токеном получает уже обновлённый.
        assert_eq!(account.renew("a2").await, Ok("a3".into()));

        let fixed = Account::new(
            AccountKind::Copilot,
            Secret {
                token: Some("gho_x".into()),
                ..Default::default()
            },
            Box::new(|_| Ok(())),
        );
        assert_eq!(fixed.bearer().await, Ok("gho_x".into()));
        assert!(matches!(
            fixed.renew("gho_x").await,
            Err(Refused::SignIn(_))
        ));
        assert!(matches!(fixed.bearer().await, Err(Refused::SignIn(_))));
    }

    #[test]
    fn a_secret_longer_than_credential_manager_allows_is_refused() {
        let long = Secret {
            refresh: Some("x".repeat(MAX_SECRET_CHARS)),
            ..Default::default()
        };
        assert!(long.to_stored().is_err());
        let short = secret("r1");
        let text = short.to_stored().unwrap();
        assert_eq!(Secret::from_stored(&text), Some(short));
        // Обычный ключ API — не секрет входа.
        assert_eq!(Secret::from_stored("sk-or-123"), None);
    }
}
