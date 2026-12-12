//! Вход в провайдера через аккаунт (ADR-035). ChatGPT и OpenRouter — PKCE с возвратом на этот
//! компьютер, GitHub Copilot — device flow. Итог входа — квитанция: секрет живёт в памяти, пока
//! форму не сохранили, как введённый, но не сохранённый ключ.

use crate::model::{ProviderRow, UiConfig};
use crate::state::AppShared;
use crate::{store, tr};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ctp_gateway::account::{Account, AccountKind, Persist, Secret, Tokens};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::State;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// client_id OAuth App PGC на GitHub с включённым device flow. Пусто — вход в Copilot в этой
/// сборке недоступен: владелец регистрирует приложение и вписывает его перед релизом.
pub const COPILOT_CLIENT_ID: &str = "";

const AGENT_NAME: &str = "Provider Gateway for Claude";
const CHATGPT_SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CHATGPT_RESOURCE: &str = "https://api.openai.com/v1";

/// Адреса входа; в тестах — заглушка.
#[derive(Clone)]
pub struct Endpoints {
    pub chatgpt_authorize: String,
    pub chatgpt_token: String,
    pub chatgpt_revoke: String,
    pub github_device: String,
    pub github_token: String,
    pub copilot_user: String,
    pub openrouter_authorize: String,
    pub openrouter_keys: String,
    /// Сколько ждать возврата из браузера.
    pub wait: Duration,
    /// На сколько удлинять опрос device flow после `slow_down` (RFC 8628: 5 с).
    pub slow_down: Duration,
}

impl Endpoints {
    pub fn real() -> Self {
        Self {
            chatgpt_authorize: "https://auth.openai.com/api/accounts/authorize".into(),
            chatgpt_token: AccountKind::ChatGpt.token_url().into(),
            chatgpt_revoke: "https://auth.openai.com/api/accounts/oauth/revoke".into(),
            github_device: "https://github.com/login/device/code".into(),
            github_token: AccountKind::Copilot.token_url().into(),
            copilot_user: "https://api.github.com/copilot_internal/user".into(),
            openrouter_authorize: "https://openrouter.ai/auth".into(),
            openrouter_keys: "https://openrouter.ai/api/v1/auth/keys".into(),
            wait: Duration::from_secs(300),
            slow_down: Duration::from_secs(5),
        }
    }
}

/// Что дал вход.
#[derive(Clone)]
pub enum Got {
    /// Обычный ключ (OpenRouter): дальше как с введённым руками.
    Key(String),
    Account(Arc<Account>),
}

#[derive(Clone)]
pub struct Login {
    pub got: Got,
    /// Кто вошёл — для формы.
    pub label: Option<String>,
    /// Адрес провайдера, который сообщил вход (Copilot `endpoints.api`).
    pub base_url: Option<String>,
    /// Выданный `client_id` (ChatGPT `oaiapp_…`).
    pub client: Option<String>,
}

/// Без секрета: ключ OpenRouter не должен попасть в журнал или вывод тестов.
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let got = match &self.got {
            Got::Key(_) => "key",
            Got::Account(account) => account.kind.as_str(),
        };
        f.debug_struct("Login")
            .field("got", &got)
            .field("label", &self.label)
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl Login {
    /// Что писать в Credential Manager под ID провайдера.
    pub fn stored(&self) -> Result<String, String> {
        match &self.got {
            Got::Key(key) => Ok(key.clone()),
            Got::Account(account) => account.secret().to_stored(),
        }
    }
}

/// Начатый вход: куда идти человеку и чем он кончится.
pub struct Begun {
    pub url: String,
    /// Код устройства, который человек вводит на странице провайдера.
    pub code: Option<String>,
    pub finish: Pin<Box<dyn Future<Output = Result<Login, String>> + Send>>,
}

pub async fn begin(
    kind: &str,
    saved_client: Option<String>,
    host_id: &str,
    endpoints: &Endpoints,
) -> Result<Begun, String> {
    match kind {
        "chatgpt" => chatgpt(saved_client, host_id, endpoints).await,
        "copilot" => copilot(COPILOT_CLIENT_ID, endpoints).await,
        "openrouter" => openrouter(endpoints).await,
        other => Err(format!("unknown sign-in kind {other:?}")),
    }
}

fn http() -> Result<reqwest::Client, String> {
    ctp_gateway::proxy::apply(reqwest::Client::builder())
        .user_agent(ctp_gateway::state::USER_AGENT)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|exc| exc.to_string())
}

fn noop() -> Persist {
    Box::new(|_| Ok(()))
}

fn denied() -> String {
    tr!("Вход отклонён", "Sign-in was declined")
}

struct Pkce {
    verifier: String,
    challenge: String,
    state: String,
}

fn pkce() -> Pkce {
    // 64 символа из [0-9a-f]: в пределах 43–128 и без запрещённых RFC 7636 знаков.
    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = uuid::Uuid::new_v4().simple().to_string();
    Pkce {
        verifier,
        challenge,
        state,
    }
}

/// Слушает возврат из браузера только на этом компьютере. `localhost` браузер может отдать
/// на `::1` — слушаем и его, если можно.
struct Loopback {
    listeners: Vec<TcpListener>,
    port: u16,
}

async fn loopback() -> Result<Loopback, String> {
    let v4 = TcpListener::bind("127.0.0.1:0").await.map_err(|exc| {
        tr!(
            "Порт для входа не открылся: {exc}",
            "No port for the sign-in: {exc}"
        )
    })?;
    let port = v4.local_addr().map_err(|exc| exc.to_string())?.port();
    let mut listeners = vec![v4];
    if let Ok(v6) = TcpListener::bind(("::1", port)).await {
        listeners.push(v6);
    }
    Ok(Loopback { listeners, port })
}

async fn accept_any(listeners: &[TcpListener]) -> std::io::Result<TcpStream> {
    let accepts = listeners.iter().map(|listener| Box::pin(listener.accept()));
    let (accepted, _, _) = futures_util::future::select_all(accepts).await;
    accepted.map(|(stream, _)| stream)
}

/// Путь и запрос из первой строки HTTP-запроса браузера.
async fn read_target(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = vec![0u8; 8192];
    let mut read = 0;
    let fill = async {
        while read < buffer.len() {
            let n = stream.read(&mut buffer[read..]).await.ok()?;
            if n == 0 {
                break;
            }
            read += n;
            if buffer[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        Some(())
    };
    tokio::time::timeout(Duration::from_secs(5), fill)
        .await
        .ok()??;
    let head = String::from_utf8_lossy(&buffer[..read]);
    let line = head.lines().next()?;
    let mut parts = line.split_whitespace();
    (parts.next()? == "GET").then_some(())?;
    parts.next().map(str::to_string)
}

async fn respond(stream: &mut TcpStream, status: &str, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{AGENT_NAME}</title>\
         <body style=\"font-family:system-ui;margin:3em\"><p>{text}</p></body>"
    );
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Ждёт один верный возврат на `path`. Чужой `state` — не наш вход: отказ странице и ждём
/// дальше. `error` или возврат без кода и `state` (так OpenRouter сообщает отказ) — отказ входа.
async fn callback(
    loopback: Loopback,
    path: &str,
    state: &str,
    wait: Duration,
) -> Result<HashMap<String, String>, String> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let accepted = tokio::time::timeout_at(deadline, accept_any(&loopback.listeners))
            .await
            .map_err(|_| {
                let minutes = wait.as_secs().div_ceil(60);
                tr!(
                    "Вход не завершён за {minutes} мин: начните заново",
                    "The sign-in did not finish in {minutes} min: start again"
                )
            })?;
        let Ok(mut stream) = accepted else { continue };
        let Some(target) = read_target(&mut stream).await else {
            continue;
        };
        let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
            continue;
        };
        if url.path() != path {
            respond(&mut stream, "404 Not Found", "").await;
            continue;
        }
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        let ours = query.get("state").map(String::as_str) == Some(state);
        if query.contains_key("error") || (!ours && !query.contains_key("code")) {
            respond(&mut stream, "200 OK", &denied()).await;
            return Err(denied());
        }
        if !ours {
            respond(
                &mut stream,
                "400 Bad Request",
                &tr!(
                    "Это не тот вход: начните его в PGC заново",
                    "This is not the sign-in PGC started"
                ),
            )
            .await;
            continue;
        }
        respond(
            &mut stream,
            "200 OK",
            &tr!(
                "Вход выполнен. Можно вернуться в Provider Gateway for Claude.",
                "Signed in. You can return to Provider Gateway for Claude."
            ),
        )
        .await;
        return Ok(query);
    }
}

/// POST form на token endpoint: токены и всё тело (там `id_token`).
async fn exchange(url: &str, form: &[(&str, &str)]) -> Result<(Tokens, Value), String> {
    let response = http()?
        .post(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(form)
        .send()
        .await
        .map_err(|exc| exc.to_string())?;
    let status = response.status();
    let value: Value = response.json().await.unwrap_or(Value::Null);
    match serde_json::from_value::<Tokens>(value.clone()) {
        Ok(tokens) if status.is_success() => Ok((tokens, value)),
        _ => {
            let why = oauth_error(&value, status);
            Err(tr!(
                "Провайдер не выдал токен: {why}",
                "The provider gave no token: {why}"
            ))
        }
    }
}

fn oauth_error(value: &Value, status: reqwest::StatusCode) -> String {
    let code = value["error"].as_str().unwrap_or("");
    let text = value["error_description"].as_str().unwrap_or("");
    match (code.is_empty(), text.is_empty()) {
        (false, false) => format!("{code}: {text}"),
        (false, true) => code.to_string(),
        (true, false) => text.to_string(),
        (true, true) => format!("HTTP {}", status.as_u16()),
    }
}

/// `email` из `id_token` — только для подписи в форме, без проверки подписи.
fn email_of(id_token: Option<&str>) -> Option<String> {
    let payload = id_token?.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    claims["email"].as_str().map(str::to_string)
}

async fn chatgpt(
    saved: Option<String>,
    host_id: &str,
    endpoints: &Endpoints,
) -> Result<Begun, String> {
    let loopback = loopback().await?;
    let redirect = format!("http://127.0.0.1:{}/auth/callback", loopback.port);
    let pkce = pkce();
    let mut url = reqwest::Url::parse(&endpoints.chatgpt_authorize).map_err(|e| e.to_string())?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair(
                "client_id",
                saved.as_deref().unwrap_or("dynamic_agent_client"),
            )
            .append_pair("redirect_uri", &redirect)
            .append_pair("scope", CHATGPT_SCOPE)
            .append_pair("state", &pkce.state)
            .append_pair("nonce", &uuid::Uuid::new_v4().simple().to_string())
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", CHATGPT_RESOURCE)
            .append_pair("ext_agent_host_id", host_id);
        if saved.is_none() {
            query.append_pair("agent_name_hint", AGENT_NAME);
        }
    }
    let endpoints = endpoints.clone();
    let finish = async move {
        let query = callback(loopback, "/auth/callback", &pkce.state, endpoints.wait).await?;
        let client = match (saved, query.get("client_id")) {
            (Some(saved), Some(got)) if *got != saved => {
                return Err(tr!(
                    "ChatGPT вернул другой client_id — вход отклонён",
                    "ChatGPT returned another client_id: the sign-in is refused"
                ));
            }
            (Some(saved), _) => saved,
            (None, Some(got)) => got.clone(),
            (None, None) => {
                return Err(tr!(
                    "ChatGPT не завершил регистрацию приложения: войдите ещё раз",
                    "ChatGPT did not finish registering the app: sign in again"
                ));
            }
        };
        let code = query.get("code").cloned().unwrap_or_default();
        let (tokens, value) = exchange(
            &endpoints.chatgpt_token,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", &pkce.verifier),
                ("client_id", &client),
                ("redirect_uri", &redirect),
                ("resource", CHATGPT_RESOURCE),
            ],
        )
        .await?;
        let scope = tokens
            .scope
            .clone()
            .or_else(|| query.get("scope").cloned())
            .unwrap_or_default();
        if !scope
            .split_whitespace()
            .any(|scope| scope == "chatgpt.tokens.use.direct")
        {
            return Err(tr!(
                "В ChatGPT не разрешено использовать план в этом приложении: разрешите при входе",
                "ChatGPT did not allow plan use in this app: allow it when signing in"
            ));
        }
        let refresh = tokens.refresh_token.clone().ok_or_else(|| {
            tr!(
                "ChatGPT не выдал refresh-токен",
                "ChatGPT gave no refresh token"
            )
        })?;
        let secret = Secret {
            refresh: Some(refresh),
            client: Some(client.clone()),
            token: None,
        };
        secret.to_stored()?;
        let account = Account::signed_in(AccountKind::ChatGpt, secret, &tokens, noop())
            .with_token_url(&endpoints.chatgpt_token);
        Ok(Login {
            got: Got::Account(Arc::new(account)),
            label: email_of(value["id_token"].as_str()),
            base_url: None,
            client: Some(client),
        })
    };
    Ok(Begun {
        url: url.to_string(),
        code: None,
        finish: Box::pin(finish),
    })
}

async fn copilot(client_id: &str, endpoints: &Endpoints) -> Result<Begun, String> {
    if client_id.is_empty() {
        return Err(tr!(
            "В этой сборке нет client_id GitHub: вход в Copilot появится, когда его впишут",
            "This build has no GitHub client_id: Copilot sign-in arrives once it is filled in"
        ));
    }
    let http = http()?;
    let device: Value = http
        .post(&endpoints.github_device)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[("client_id", client_id), ("scope", "read:user")])
        .send()
        .await
        .map_err(|exc| exc.to_string())?
        .json()
        .await
        .map_err(|exc| exc.to_string())?;
    let (Some(device_code), Some(user_code), Some(page)) = (
        device["device_code"].as_str().map(str::to_string),
        device["user_code"].as_str().map(str::to_string),
        device["verification_uri"].as_str().map(str::to_string),
    ) else {
        let why = oauth_error(&device, reqwest::StatusCode::OK);
        return Err(tr!(
            "GitHub не выдал код устройства: {why}",
            "GitHub gave no device code: {why}"
        ));
    };
    let interval = Duration::from_secs(device["interval"].as_u64().unwrap_or(5));
    let expires = Duration::from_secs(device["expires_in"].as_u64().unwrap_or(900));
    let client_id = client_id.to_string();
    let endpoints = endpoints.clone();
    let finish = async move {
        let tokens = poll(
            &http,
            &endpoints.github_token,
            &client_id,
            &device_code,
            interval,
            expires,
            endpoints.slow_down,
        )
        .await?;
        let response = http
            .get(&endpoints.copilot_user)
            .bearer_auth(&tokens.access_token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|exc| exc.to_string())?;
        let no_copilot = || {
            tr!(
                "У этого аккаунта GitHub нет Copilot",
                "This GitHub account has no Copilot"
            )
        };
        if !response.status().is_success() {
            return Err(no_copilot());
        }
        let user: Value = response.json().await.unwrap_or(Value::Null);
        if user["chat_enabled"] == json!(false) {
            return Err(no_copilot());
        }
        let secret = match tokens.refresh_token.clone() {
            Some(refresh) => Secret {
                refresh: Some(refresh),
                client: Some(client_id.clone()),
                token: None,
            },
            None => Secret {
                token: Some(tokens.access_token.clone()),
                ..Default::default()
            },
        };
        secret.to_stored()?;
        let label = user["login"]
            .as_str()
            .map(|login| match user["copilot_plan"].as_str() {
                Some(plan) => format!("{login} ({plan})"),
                None => login.to_string(),
            });
        let account = Account::signed_in(AccountKind::Copilot, secret, &tokens, noop())
            .with_token_url(&endpoints.github_token);
        Ok(Login {
            got: Got::Account(Arc::new(account)),
            label,
            base_url: Some(
                user["endpoints"]["api"]
                    .as_str()
                    .unwrap_or("https://api.githubcopilot.com")
                    .trim_end_matches('/')
                    .to_string(),
            ),
            client: None,
        })
    };
    Ok(Begun {
        url: page,
        code: Some(user_code),
        finish: Box::pin(finish),
    })
}

/// Опрос device flow (RFC 8628) до токена, отказа или конца срока кода.
async fn poll(
    http: &reqwest::Client,
    url: &str,
    client_id: &str,
    device_code: &str,
    mut interval: Duration,
    expires: Duration,
    slow_down: Duration,
) -> Result<Tokens, String> {
    let deadline = tokio::time::Instant::now() + expires;
    let expired = || {
        tr!(
            "Код устарел: начните вход заново",
            "The code expired: start the sign-in again"
        )
    };
    loop {
        tokio::time::sleep(interval).await;
        if tokio::time::Instant::now() >= deadline {
            return Err(expired());
        }
        let sent = http
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .form(&[
                ("client_id", client_id),
                ("device_code", device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .await;
        // Сеть пропала на минуту — опрос продолжается до конца срока кода.
        let Ok(response) = sent else { continue };
        let value: Value = response.json().await.unwrap_or(Value::Null);
        if let Ok(tokens) = serde_json::from_value::<Tokens>(value.clone()) {
            return Ok(tokens);
        }
        match value["error"].as_str() {
            Some("authorization_pending") | None => {}
            Some("slow_down") => interval += slow_down,
            Some("expired_token") => return Err(expired()),
            Some("access_denied") => return Err(denied()),
            Some(_) => {
                let why = oauth_error(&value, reqwest::StatusCode::OK);
                return Err(tr!(
                    "GitHub отказал во входе: {why}",
                    "GitHub refused the sign-in: {why}"
                ));
            }
        }
    }
}

async fn openrouter(endpoints: &Endpoints) -> Result<Begun, String> {
    let loopback = loopback().await?;
    // OpenRouter документирует `localhost` на любом порту.
    let redirect = format!("http://localhost:{}/callback", loopback.port);
    let pkce = pkce();
    let mut url =
        reqwest::Url::parse(&endpoints.openrouter_authorize).map_err(|e| e.to_string())?;
    url.query_pairs_mut()
        .append_pair("callback_url", &redirect)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &pkce.state)
        .append_pair("key_label", AGENT_NAME);
    let endpoints = endpoints.clone();
    let finish = async move {
        let query = callback(loopback, "/callback", &pkce.state, endpoints.wait).await?;
        let code = query.get("code").cloned().unwrap_or_default();
        let response = http()?
            .post(&endpoints.openrouter_keys)
            .json(&json!({
                "code": code,
                "code_verifier": pkce.verifier,
                "code_challenge_method": "S256",
            }))
            .send()
            .await
            .map_err(|exc| exc.to_string())?;
        let status = response.status();
        let value: Value = response.json().await.unwrap_or(Value::Null);
        match value["key"].as_str() {
            Some(key) if status.is_success() && !key.is_empty() => Ok(Login {
                got: Got::Key(key.to_string()),
                label: None,
                base_url: None,
                client: None,
            }),
            _ => {
                let status = status.as_u16();
                Err(tr!(
                    "OpenRouter не выдал ключ: HTTP {status}",
                    "OpenRouter gave no key: HTTP {status}"
                ))
            }
        }
    };
    Ok(Begun {
        url: url.to_string(),
        code: None,
        finish: Box::pin(finish),
    })
}

/// Открыть адрес входа в браузере по умолчанию. Адрес собран здесь же, не пришёл из окна.
pub fn open_in_browser(url: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (verb, target) = (wide("open"), wide(url));
        // SAFETY: обе строки — живые на время вызова буферы UTF-16 с нулём в конце; остальные
        // указатели нулевые, как разрешает ShellExecuteW.
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(not(windows))]
    let _ = url;
}

enum Ticket {
    Pending {
        url: String,
        task: tokio::task::AbortHandle,
    },
    Done(Login),
    Failed(String),
}

/// Квитанции входа (до сохранения формы) и входы сохранённых провайдеров: один `Account` на
/// провайдера для шлюза и проверок — одноразовый refresh-токен не обновляют два хозяина.
#[derive(Default)]
pub struct Logins {
    tickets: Mutex<HashMap<String, Ticket>>,
    accounts: Mutex<HashMap<String, Arc<Account>>>,
}

impl Logins {
    fn finish(&self, ticket: &str, result: Result<Login, String>) {
        let mut tickets = self.tickets.lock().unwrap();
        // Отменённую квитанцию уже убрали: её итог не нужен.
        if tickets.contains_key(ticket) {
            let state = match result {
                Ok(login) => Ticket::Done(login),
                Err(why) => Ticket::Failed(why),
            };
            tickets.insert(ticket.to_string(), state);
        }
    }

    /// Итог входа по квитанции; вход ещё идёт или не удался — отказ с причиной.
    pub fn done(&self, ticket: &str) -> Result<Login, String> {
        match self.tickets.lock().unwrap().get(ticket) {
            Some(Ticket::Done(login)) => Ok(login.clone()),
            Some(Ticket::Failed(why)) => Err(why.clone()),
            Some(Ticket::Pending { .. }) => Err(tr!(
                "Вход ещё не завершён",
                "The sign-in has not finished yet"
            )),
            None => Err(tr!(
                "Вход устарел: войдите заново",
                "The sign-in is gone: sign in again"
            )),
        }
    }

    pub fn forget(&self, ticket: &str) {
        if let Some(Ticket::Pending { task, .. }) = self.tickets.lock().unwrap().remove(ticket) {
            task.abort();
        }
    }

    #[cfg(test)]
    pub fn insert_done(&self, ticket: &str, login: Login) {
        self.tickets
            .lock()
            .unwrap()
            .insert(ticket.to_string(), Ticket::Done(login));
    }

    /// Вход сохранённого провайдера: тот же, что уже живёт, иначе из Credential Manager.
    pub fn account(&self, row: &ProviderRow) -> Option<Arc<Account>> {
        let kind = AccountKind::parse(row.account.as_deref()?)?;
        let mut accounts = self.accounts.lock().unwrap();
        if let Some(account) = accounts.get(&row.id) {
            return Some(account.clone());
        }
        let secret = Secret::from_stored(&store::get_key(&row.id)?)?;
        let account = Arc::new(Account::new(kind, secret, persist_to(&row.id)));
        accounts.insert(row.id.clone(), account.clone());
        Some(account)
    }

    /// Вход из квитанции стал входом провайдера `id`: обновлённые токены пишутся под ним.
    pub fn adopt(&self, id: &str, account: Arc<Account>) {
        account.set_persist(persist_to(id));
        self.accounts
            .lock()
            .unwrap()
            .insert(id.to_string(), account);
    }

    pub fn drop_account(&self, id: &str) -> Option<Arc<Account>> {
        self.accounts.lock().unwrap().remove(id)
    }

    pub fn warning(&self, id: &str) -> Option<String> {
        self.accounts.lock().unwrap().get(id)?.warning()
    }
}

fn persist_to(id: &str) -> Persist {
    let id = id.to_string();
    Box::new(move |secret| store::set_key(&id, &secret.to_stored()?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginInput {
    /// `chatgpt` | `copilot` | `openrouter`.
    pub kind: String,
    /// Сохранённый провайдер: повторный вход ChatGPT идёт с его `client_id`.
    #[serde(default)]
    pub provider_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginStarted {
    pub ticket: String,
    pub url: String,
    pub code: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginStatus {
    /// `pending` | `done` | `failed`.
    pub state: &'static str,
    pub message: Option<String>,
    pub label: Option<String>,
    pub base_url: Option<String>,
}

#[tauri::command]
pub async fn account_login(
    shared: State<'_, AppShared>,
    input: LoginInput,
) -> Result<LoginStarted, String> {
    let (client, host_id) = {
        let mut config = shared.config.lock().unwrap();
        let client = input
            .provider_id
            .as_deref()
            .and_then(|id| config.providers.iter().find(|p| p.id == id))
            .and_then(|row| row.account_client.clone());
        // Один на компьютер и навсегда: ChatGPT узнаёт по нему этот PGC (ADR-035).
        if config.host_id.is_none() {
            config.host_id = Some(format!("urn:uuid:{}", uuid::Uuid::new_v4()));
            store::save(&shared.config_dir, &config).map_err(|exc| exc.to_string())?;
        }
        (client, config.host_id.clone().unwrap_or_default())
    };
    let begun = begin(&input.kind, client, &host_id, &Endpoints::real()).await?;
    open_in_browser(&begun.url);
    let ticket = uuid::Uuid::new_v4().simple().to_string();
    let logins = shared.logins.clone();
    let owned = ticket.clone();
    let finish = begun.finish;
    let mut tickets = shared.logins.tickets.lock().unwrap();
    let task = tauri::async_runtime::spawn(async move {
        let result = finish.await;
        if let Err(why) = &result {
            tracing::info!(why = %why, "sign-in did not finish");
        }
        logins.finish(&owned, result);
    })
    .inner()
    .abort_handle();
    tickets.insert(
        ticket.clone(),
        Ticket::Pending {
            url: begun.url.clone(),
            task,
        },
    );
    Ok(LoginStarted {
        ticket,
        url: begun.url,
        code: begun.code,
    })
}

#[tauri::command]
pub fn account_login_status(shared: State<'_, AppShared>, ticket: String) -> LoginStatus {
    let tickets = shared.logins.tickets.lock().unwrap();
    let blank = |state: &'static str, message: Option<String>| LoginStatus {
        state,
        message,
        label: None,
        base_url: None,
    };
    match tickets.get(&ticket) {
        Some(Ticket::Pending { .. }) => blank("pending", None),
        Some(Ticket::Done(login)) => LoginStatus {
            state: "done",
            message: None,
            label: login.label.clone(),
            base_url: login.base_url.clone(),
        },
        Some(Ticket::Failed(why)) => blank("failed", Some(why.clone())),
        None => blank(
            "failed",
            Some(tr!("Вход отменён", "The sign-in was cancelled")),
        ),
    }
}

#[tauri::command]
pub fn account_login_cancel(shared: State<'_, AppShared>, ticket: String) {
    shared.logins.forget(&ticket);
}

/// Открыть страницу входа ещё раз: адрес — из квитанции, не из окна.
#[tauri::command]
pub fn account_login_open(shared: State<'_, AppShared>, ticket: String) {
    if let Some(Ticket::Pending { url, .. }) = shared.logins.tickets.lock().unwrap().get(&ticket) {
        open_in_browser(url);
    }
}

/// «Выйти»: вход забыт везде, токен ChatGPT отозван у OpenAI.
#[tauri::command]
pub async fn account_logout(shared: State<'_, AppShared>, id: String) -> Result<UiConfig, String> {
    let row = {
        let config = shared.config.lock().unwrap();
        config.providers.iter().find(|p| p.id == id).cloned()
    };
    let account = shared
        .logins
        .drop_account(&id)
        .or_else(|| row.as_ref().and_then(|row| shared.logins.account(row)));
    shared.logins.drop_account(&id);
    if let Some(account) = account {
        account.sign_out().await;
        if account.kind == AccountKind::ChatGpt {
            revoke(&Endpoints::real().chatgpt_revoke, &account.secret()).await;
        }
    }
    store::delete_key(&id);
    let mut config = shared.config.lock().unwrap();
    let mut next = config.clone();
    if let Some(row) = next.providers.iter_mut().find(|p| p.id == id) {
        row.account_label = None;
    }
    store::save(&shared.config_dir, &next).map_err(|exc| exc.to_string())?;
    *config = next;
    Ok(store::ui_config(&config, &shared.config_dir))
}

/// Отзыв refresh-токена у OpenAI; не вышло — вход всё равно забыт здесь.
async fn revoke(url: &str, secret: &Secret) {
    let (Some(token), Some(client)) = (&secret.refresh, &secret.client) else {
        return;
    };
    let Ok(http) = http() else { return };
    let sent = http
        .post(url)
        .form(&[
            ("token", token.as_str()),
            ("token_type_hint", "refresh_token"),
            ("client_id", client.as_str()),
        ])
        .send()
        .await;
    if let Err(exc) = sent {
        tracing::warn!(error = %exc, "ChatGPT sign-in was not revoked");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn endpoints(server: &MockServer) -> Endpoints {
        let at = |path: &str| format!("{}{path}", server.uri());
        Endpoints {
            chatgpt_authorize: at("/authorize"),
            chatgpt_token: at("/token"),
            chatgpt_revoke: at("/revoke"),
            github_device: at("/device"),
            github_token: at("/token"),
            copilot_user: at("/user"),
            openrouter_authorize: at("/auth"),
            openrouter_keys: at("/keys"),
            wait: Duration::from_secs(5),
            slow_down: Duration::from_millis(150),
        }
    }

    async fn device_server(polls: Vec<Value>) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/device"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_code": "dc-1", "user_code": "ABCD-1234",
                "verification_uri": "https://github.com/login/device",
                "expires_in": 900, "interval": 0
            })))
            .mount(&server)
            .await;
        for (n, answer) in polls.into_iter().enumerate() {
            Mock::given(method("POST"))
                .and(path("/token"))
                .and(body_string_contains("device_code=dc-1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .up_to_n_times(1)
                .with_priority(u8::try_from(n + 1).unwrap())
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "login": "octo", "copilot_plan": "individual", "chat_enabled": true,
                "endpoints": {"api": "https://api.individual.githubcopilot.com"}
            })))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn device_flow_waits_slows_down_and_signs_in() {
        let server = device_server(vec![
            json!({"error": "authorization_pending"}),
            json!({"error": "slow_down", "interval": 5}),
            json!({"access_token": "gho_1", "token_type": "bearer", "scope": "read:user"}),
        ])
        .await;
        let begun = copilot("test-client", &endpoints(&server)).await.unwrap();
        assert_eq!(begun.code.as_deref(), Some("ABCD-1234"));
        assert_eq!(begun.url, "https://github.com/login/device");
        let started = std::time::Instant::now();
        let login = begun.finish.await.unwrap();
        // После `slow_down` интервал вырос.
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(login.label.as_deref(), Some("octo (individual)"));
        assert_eq!(
            login.base_url.as_deref(),
            Some("https://api.individual.githubcopilot.com")
        );
        let Got::Account(account) = login.got else {
            panic!("expected an account");
        };
        assert_eq!(account.bearer().await, Ok("gho_1".into()));
        // Бессрочный токен: в Credential Manager идёт он сам.
        assert_eq!(account.secret().token.as_deref(), Some("gho_1"));
    }

    #[tokio::test]
    async fn device_flow_reports_a_refusal_and_an_expired_code() {
        let server = device_server(vec![json!({"error": "access_denied"})]).await;
        let begun = copilot("test-client", &endpoints(&server)).await.unwrap();
        assert_eq!(begun.finish.await.err(), Some(denied()));

        let server = device_server(vec![json!({"error": "expired_token"})]).await;
        let begun = copilot("test-client", &endpoints(&server)).await.unwrap();
        assert_eq!(
            begun.finish.await.err(),
            Some(tr!(
                "Код устарел: начните вход заново",
                "The code expired: start the sign-in again"
            ))
        );
    }

    #[tokio::test]
    async fn device_flow_stops_when_the_code_runs_out() {
        let tokens = Duration::from_millis(300);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"error": "authorization_pending"})),
            )
            .mount(&server)
            .await;
        let http = http().unwrap();
        let started = std::time::Instant::now();
        let result = poll(
            &http,
            &format!("{}/token", server.uri()),
            "c",
            "dc",
            Duration::from_millis(50),
            tokens,
            Duration::ZERO,
        )
        .await;
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn cancelling_a_sign_in_stops_the_polling() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"error": "authorization_pending"})),
            )
            .mount(&server)
            .await;
        let logins = Logins::default();
        let (http, url) = (http().unwrap(), format!("{}/token", server.uri()));
        // tokio, а не рантайм Tauri: тот глобальный, и тест `runtime` ставит его сам.
        let task = tokio::spawn(async move {
            let step = Duration::from_millis(20);
            let _ = poll(
                &http,
                &url,
                "c",
                "dc",
                step,
                Duration::from_secs(60),
                Duration::ZERO,
            )
            .await;
        })
        .abort_handle();
        logins.tickets.lock().unwrap().insert(
            "t".into(),
            Ticket::Pending {
                url: String::new(),
                task,
            },
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        logins.forget("t");
        tokio::time::sleep(Duration::from_millis(60)).await;
        let polled = server.received_requests().await.unwrap().len();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(polled > 0);
        assert_eq!(server.received_requests().await.unwrap().len(), polled);
        assert!(logins.done("t").is_err());
    }

    #[tokio::test]
    async fn copilot_without_a_client_id_refuses_before_any_request() {
        let server = MockServer::start().await;
        let refused = copilot("", &endpoints(&server)).await.err().unwrap();
        assert!(refused.contains("client_id"), "{refused}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn copilot_says_so_when_the_account_has_no_copilot() {
        let server = device_server(vec![json!({"access_token": "gho_1"})]).await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chat_enabled": false})))
            .with_priority(1)
            .mount(&server)
            .await;
        let begun = copilot("test-client", &endpoints(&server)).await.unwrap();
        let refused = begun.finish.await.err().unwrap();
        assert!(refused.contains("Copilot"), "{refused}");
    }

    /// Браузер: идёт на `redirect_uri` (или `callback_url`) с параметрами.
    async fn browse(authorize: &str, redirect_key: &str, extra: &[(&str, &str)]) -> u16 {
        let url = reqwest::Url::parse(authorize).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        let mut back = reqwest::Url::parse(&query[redirect_key]).unwrap();
        // `localhost` у теста — тот же 127.0.0.1.
        back.set_host(Some("127.0.0.1")).unwrap();
        for (name, value) in extra {
            let value = if *value == "$state" {
                &query["state"]
            } else {
                *value
            };
            back.query_pairs_mut().append_pair(name, value);
        }
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(back)
            .send()
            .await
            .map(|r| r.status().as_u16())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn chatgpt_takes_only_its_own_callback_and_exchanges_the_code() {
        let server = MockServer::start().await;
        let id_token = format!(
            "x.{}.y",
            URL_SAFE_NO_PAD.encode(json!({"email": "me@example.com"}).to_string())
        );
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=c-1"))
            .and(body_string_contains("client_id=oaiapp_new"))
            .and(body_string_contains("code_verifier="))
            .and(body_string_contains("redirect_uri=http%3A%2F%2F127.0.0.1"))
            .and(body_string_contains(
                "resource=https%3A%2F%2Fapi.openai.com%2Fv1",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "at-1", "refresh_token": "rt-1", "expires_in": 3600,
                "scope": CHATGPT_SCOPE, "id_token": id_token
            })))
            .expect(1)
            .mount(&server)
            .await;
        let begun = chatgpt(None, "urn:uuid:host", &endpoints(&server))
            .await
            .unwrap();
        assert!(begun.url.contains("client_id=dynamic_agent_client"));
        assert!(
            begun
                .url
                .contains("agent_name_hint=Provider+Gateway+for+Claude")
        );
        assert!(begun.url.contains("ext_agent_host_id=urn%3Auuid%3Ahost"));
        let url = begun.url.clone();
        let waiting = tokio::spawn(begun.finish);
        // Чужой state не принимается, вход ждёт дальше.
        assert_eq!(
            browse(
                &url,
                "redirect_uri",
                &[("code", "evil"), ("state", "other")]
            )
            .await,
            400
        );
        assert_eq!(
            browse(
                &url,
                "redirect_uri",
                &[
                    ("code", "c-1"),
                    ("state", "$state"),
                    ("client_id", "oaiapp_new")
                ]
            )
            .await,
            200
        );
        let login = waiting.await.unwrap().unwrap();
        assert_eq!(login.client.as_deref(), Some("oaiapp_new"));
        assert_eq!(login.label.as_deref(), Some("me@example.com"));
        let stored = Secret::from_stored(&login.stored().unwrap()).unwrap();
        assert_eq!(stored.refresh.as_deref(), Some("rt-1"));
        assert_eq!(stored.client.as_deref(), Some("oaiapp_new"));
    }

    #[tokio::test]
    async fn chatgpt_refusals_end_the_sign_in() {
        let server = MockServer::start().await;
        // Человек отказал на странице OpenAI.
        let begun = chatgpt(None, "h", &endpoints(&server)).await.unwrap();
        let url = begun.url.clone();
        let waiting = tokio::spawn(begun.finish);
        browse(
            &url,
            "redirect_uri",
            &[("error", "access_denied"), ("state", "$state")],
        )
        .await;
        assert_eq!(waiting.await.unwrap().err(), Some(denied()));

        // Повторный вход вернул чужой client_id.
        let begun = chatgpt(Some("oaiapp_saved".into()), "h", &endpoints(&server))
            .await
            .unwrap();
        assert!(
            begun.url.contains("client_id=oaiapp_saved") && !begun.url.contains("agent_name_hint")
        );
        let url = begun.url.clone();
        let waiting = tokio::spawn(begun.finish);
        browse(
            &url,
            "redirect_uri",
            &[
                ("code", "c"),
                ("state", "$state"),
                ("client_id", "oaiapp_other"),
            ],
        )
        .await;
        assert!(waiting.await.unwrap().unwrap_err().contains("client_id"));

        // План в этом приложении не разрешён: в scope нет `chatgpt.tokens.use.direct`.
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "a", "refresh_token": "r", "scope": "openid profile email"
            })))
            .mount(&server)
            .await;
        let begun = chatgpt(Some("oaiapp_saved".into()), "h", &endpoints(&server))
            .await
            .unwrap();
        let url = begun.url.clone();
        let waiting = tokio::spawn(begun.finish);
        browse(&url, "redirect_uri", &[("code", "c"), ("state", "$state")]).await;
        assert!(waiting.await.unwrap().unwrap_err().contains("ChatGPT"));
    }

    #[tokio::test]
    async fn a_sign_in_nobody_finishes_times_out() {
        let server = MockServer::start().await;
        let mut endpoints = endpoints(&server);
        endpoints.wait = Duration::from_millis(200);
        let begun = chatgpt(None, "h", &endpoints).await.unwrap();
        assert!(begun.finish.await.is_err());
    }

    #[tokio::test]
    async fn openrouter_trades_the_code_for_a_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/keys"))
            .and(body_string_contains("\"code\":\"or-code\""))
            .and(body_string_contains("\"code_challenge_method\":\"S256\""))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"key": "sk-or-v1-x", "user_id": "u"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let begun = openrouter(&endpoints(&server)).await.unwrap();
        assert!(begun.url.contains("callback_url=http%3A%2F%2Flocalhost%3A"));
        let url = begun.url.clone();
        let waiting = tokio::spawn(begun.finish);
        browse(
            &url,
            "callback_url",
            &[("code", "or-code"), ("state", "$state")],
        )
        .await;
        let login = waiting.await.unwrap().unwrap();
        assert_eq!(login.stored().unwrap(), "sk-or-v1-x");
    }
}
