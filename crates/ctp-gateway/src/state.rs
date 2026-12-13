use crate::account::{Account, AccountKind};
use crate::upstream::Failure;
use ctp_core::alias::strip_1m;
use ctp_core::config::{ProviderConfig, ProvidersFile};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    OpenAi,
    Anthropic,
}

#[derive(Clone, Debug)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key: String,
    pub headers: BTreeMap<String, String>,
    pub chat_completions_url: Option<String>,
    pub max_tokens_field: Option<String>,
    pub extra_body: serde_json::Map<String, Value>,
    /// Поля тела по модели (ADR-029); в запрос — через [`Provider::for_model`].
    pub model_body: BTreeMap<String, serde_json::Map<String, Value>>,
    pub include_usage: bool,
    /// Потолок уровня рассуждения; `None` — `reasoning_effort` провайдеру не шлём.
    pub max_effort: Option<&'static str>,
    pub default_effort: Option<&'static str>,
    /// Заголовок для ID разговора (см. `ProviderConfig::session_header`).
    pub session_header: Option<String>,
    /// Вход через аккаунт (ADR-035): вид — из конфига, сам вход приложение подключает после.
    pub account_kind: Option<AccountKind>,
    pub account: Option<Arc<Account>>,
}

/// Заголовки Copilot, которые просит его API (по клиенту OpenCode, партнёра GitHub).
const COPILOT_HEADERS: [(&str, &str); 2] = [
    ("X-GitHub-Api-Version", "2026-08-01"),
    ("Openai-Intent", "conversation-edits"),
];

/// Провайдер на домене `domain` или его поддомене (свои умолчания по адресу, ADR-030).
pub(crate) fn on_host(base_url: &str, domain: &str) -> bool {
    let host = base_url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', ':']).next())
        .unwrap_or("")
        .to_ascii_lowercase();
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|sub| sub.ends_with('.'))
}

/// Заголовки атрибуции приложения, которые просит OpenRouter, если человек не задал свои.
fn headers_for(cfg: &ProviderConfig) -> BTreeMap<String, String> {
    let mut headers = cfg.headers.clone();
    if on_host(&cfg.base_url, "openrouter.ai") {
        let set = |names: &[&str]| {
            cfg.headers
                .keys()
                .any(|key| names.iter().any(|name| key.eq_ignore_ascii_case(name)))
        };
        if !set(&["http-referer"]) {
            headers.insert(
                "HTTP-Referer".into(),
                "https://github.com/d-ridelman/provider-gateway-for-claude".into(),
            );
        }
        if !set(&["x-openrouter-title", "x-title"]) {
            headers.insert(
                "X-OpenRouter-Title".into(),
                "Provider Gateway for Claude".into(),
            );
        }
    }
    if account_kind(cfg) == Some(AccountKind::Copilot) {
        for (name, value) in COPILOT_HEADERS {
            if !cfg.headers.keys().any(|key| key.eq_ignore_ascii_case(name)) {
                headers.insert(name.into(), value.into());
            }
        }
    }
    headers
}

fn account_kind(cfg: &ProviderConfig) -> Option<AccountKind> {
    let value = cfg.account.as_deref()?.trim();
    let kind = AccountKind::parse(value);
    if kind.is_none() && !value.is_empty() {
        tracing::warn!(provider = %cfg.id, value, "unknown account kind skipped");
    }
    kind
}

/// Заголовок ID разговора: из конфига, для OpenCode (`opencode.ai`) — `x-opencode-session`
/// (без него OpenCode Go отвечает `MissingSessionID`), для OpenRouter — `x-session-id` (держит
/// разговор на одном провайдере, кеш не теряется).
fn session_header_for(cfg: &ProviderConfig) -> Option<String> {
    if let Some(name) = cfg.session_header.as_deref().map(str::trim) {
        if name.is_empty() || name.eq_ignore_ascii_case("off") {
            return None;
        }
        if axum::http::HeaderName::from_bytes(name.as_bytes()).is_err() {
            tracing::warn!(provider = %cfg.id, name, "invalid session_header skipped");
            return None;
        }
        return Some(name.to_ascii_lowercase());
    }
    if on_host(&cfg.base_url, "opencode.ai") {
        Some("x-opencode-session".into())
    } else if on_host(&cfg.base_url, "openrouter.ai") {
        Some("x-session-id".into())
    } else {
        None
    }
}

/// ID разговора Claude Code: заголовок `X-Claude-Code-Session-Id`, иначе `metadata.user_id`
/// (JSON с `session_id` у новых версий, `user_…_session_<id>` у старых).
pub fn session_id(headers: &axum::http::HeaderMap, body: &Value) -> Option<String> {
    let header = headers
        .get("x-claude-code-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(id) = header {
        return Some(id.to_string());
    }
    let user = body.pointer("/metadata/user_id")?.as_str()?;
    let id = match serde_json::from_str::<Value>(user) {
        Ok(parsed) => parsed.get("session_id")?.as_str()?.to_string(),
        Err(_) => user.rsplit_once("_session_")?.1.to_string(),
    };
    (!id.is_empty()).then_some(id)
}

impl Provider {
    /// Провайдер для запроса к модели: её поля (ADR-029) поверх `extra_body`. Дальше они
    /// идут как `extra_body`: вливаются последними, лесенка их не трогает.
    pub fn for_model(&self, model: &str) -> std::borrow::Cow<'_, Self> {
        match self.model_body.get(strip_1m(model)) {
            Some(fields) if !fields.is_empty() => {
                let mut provider = self.clone();
                provider.extra_body.extend(fields.clone());
                std::borrow::Cow::Owned(provider)
            }
            _ => std::borrow::Cow::Borrowed(self),
        }
    }

    /// Заголовок ID разговора и значение, если провайдер его ждёт. Нет ID от Claude
    /// (проверка, список моделей) или он не годится в заголовок — свежий: без кеша провайдера
    /// лучше, чем отказ. Тот же заголовок в `headers` провайдера главнее — тогда ничего.
    pub fn session_pair(
        &self,
        session: Option<&str>,
    ) -> Option<(axum::http::HeaderName, axum::http::HeaderValue)> {
        let name =
            axum::http::HeaderName::from_bytes(self.session_header.as_deref()?.as_bytes()).ok()?;
        if self
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case(name.as_str()))
        {
            return None;
        }
        let value = session
            // http пропускает байты ≥ 0x80, провайдеры — нет: только печатный ASCII.
            .filter(|id| id.bytes().all(|b| b.is_ascii_graphic()))
            .and_then(|id| axum::http::HeaderValue::from_str(id).ok())
            .or_else(|| {
                let fresh = format!("ses_{}", uuid::Uuid::new_v4().simple());
                axum::http::HeaderValue::from_str(&fresh).ok()
            })?;
        Some((name, value))
    }
}

pub const USER_AGENT: &str = concat!("provider-gateway-for-claude/", env!("CARGO_PKG_VERSION"));

/// Уровни рассуждения Claude по возрастанию (как в Claude Desktop).
pub const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

fn effort_level(value: Option<&str>, provider: &str, field: &str) -> Option<&'static str> {
    let value = value?.trim().to_ascii_lowercase();
    if value.is_empty() || value == "off" {
        return None;
    }
    let level = EFFORT_LEVELS.iter().copied().find(|l| *l == value);
    if level.is_none() {
        tracing::warn!(provider, field, value, "unknown reasoning level skipped");
    }
    level
}

impl Provider {
    /// `reasoning_effort` для провайдера: при `thinking.type = disabled` или
    /// `output_config.effort = none/off` — ничего (даже при заданном `default_effort`);
    /// иначе явный `output_config.effort`, бюджет `thinking.type = enabled` или уровень по
    /// умолчанию, не выше потолка. Без потолка — ничего.
    pub fn reasoning_effort(&self, body: &Value) -> Option<&'static str> {
        let max = self.max_effort?;
        let thinking_type = body
            .pointer("/thinking/type")
            .and_then(Value::as_str)
            .map(|t| t.trim().to_ascii_lowercase());
        if thinking_type.as_deref() == Some("disabled") {
            return None;
        }
        // Значение из запроса без предупреждения: его пишет клиент, а не человек в конфиге.
        let explicit = body
            .pointer("/output_config/effort")
            .and_then(Value::as_str)
            .map(|e| e.trim().to_ascii_lowercase());
        if matches!(explicit.as_deref(), Some("none" | "off")) {
            return None;
        }
        let from_effort = explicit
            .as_deref()
            .and_then(|e| EFFORT_LEVELS.iter().copied().find(|l| *l == e));
        let from_budget = if from_effort.is_none() && thinking_type.as_deref() == Some("enabled") {
            match body
                .pointer("/thinking/budget_tokens")
                .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|_| i64::MAX)))
            {
                Some(budget) if budget <= 0 => return None,
                Some(budget) if budget <= 4096 => Some("low"),
                Some(budget) if budget <= 16384 => Some("medium"),
                Some(_) => Some("high"),
                None => None,
            }
        } else {
            None
        };
        let requested = from_effort.or(from_budget).or(self.default_effort)?;
        let rank = |level: &str| EFFORT_LEVELS.iter().position(|l| *l == level).unwrap_or(0);
        Some(if rank(requested) > rank(max) {
            max
        } else {
            requested
        })
    }

    /// Уровень `output_config.effort` для сквозного Anthropic-пути: не подменяем ручной
    /// `thinking.type = enabled`, если клиент не просил `output_config.effort`.
    pub fn anthropic_effort(&self, body: &Value) -> Option<&'static str> {
        let manual = body
            .pointer("/thinking/type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("enabled"));
        let has_effort = body
            .pointer("/output_config/effort")
            .and_then(Value::as_str)
            .is_some_and(|e| {
                let e = e.trim().to_ascii_lowercase();
                EFFORT_LEVELS.contains(&e.as_str())
            });
        if manual && !has_effort {
            return None;
        }
        self.reasoning_effort(body)
    }

    /// URL OpenAI Chat Completions. `base_url` может быть и `https://host`,
    /// и `https://host/v1`, и `https://host/v1beta/openai` (Gemini).
    pub fn chat_url(&self) -> String {
        if let Some(url) = &self.chat_completions_url {
            return url.clone();
        }
        format!("{}/chat/completions", self.openai_root())
    }

    /// URL Responses API (ChatGPT по подписке, ADR-035).
    pub fn responses_url(&self) -> String {
        format!("{}/responses", self.openai_root())
    }

    /// URL списка моделей: OpenAI `…/models` рядом с `chat/completions`,
    /// Anthropic `…/v1/models`.
    pub fn models_url(&self) -> String {
        if self.kind == ProviderKind::Anthropic {
            return self.anthropic_url("/models", None);
        }
        match self
            .chat_completions_url
            .as_deref()
            .and_then(|url| url.strip_suffix("/chat/completions"))
        {
            Some(root) => format!("{root}/models"),
            None => format!("{}/models", self.openai_root()),
        }
    }

    fn openai_root(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/v1")
            || base.ends_with("/openai")
            || base.ends_with("/v1beta/openai")
            || base.ends_with("/api/v1")
        {
            base.to_string()
        } else {
            format!("{base}/v1")
        }
    }

    /// URL Anthropic Messages. `https://host` → `https://host/v1/messages`,
    /// `https://host/v1` → `https://host/v1/messages`.
    pub fn anthropic_url(&self, path: &str, query: Option<&str>) -> String {
        let base = self.base_url.trim_end_matches('/');
        let base = base.strip_suffix("/v1").unwrap_or(base);
        let mut url = format!("{base}/v1{path}");
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        url
    }

    /// Имя поля лимита ответа. Свежие модели OpenAI хотят `max_completion_tokens`,
    /// остальные — `max_tokens`.
    pub fn max_tokens_key(&self, model: &str) -> Option<String> {
        match self.max_tokens_field.as_deref() {
            Some("none") => None,
            Some("max_completion_tokens") => Some("max_completion_tokens".into()),
            Some("max_tokens") => Some("max_tokens".into()),
            Some(_) => Some("max_tokens".into()),
            None if is_new_openai_model(model) => Some("max_completion_tokens".into()),
            None => Some("max_tokens".into()),
        }
    }
}

fn is_new_openai_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("gpt-5")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
}

#[derive(Clone, Debug)]
pub struct Route {
    pub provider: usize,
    pub model: String,
    pub alias: String,
}

#[derive(Clone, Debug)]
pub struct ModelRouter {
    pub providers: Vec<Provider>,
    pub routes: Vec<(String, Route)>,
    route_index: HashMap<String, usize>,
    by_model: HashMap<String, Route>,
    pub default: Option<Route>,
    /// Модель на случай, когда основная не дала пригодного ответа (ADR-023).
    pub backup: Option<Route>,
}

impl ModelRouter {
    pub fn new(file: ProvidersFile) -> anyhow::Result<Self> {
        if file.providers.is_empty() {
            anyhow::bail!("no providers configured");
        }

        let mut providers = Vec::with_capacity(file.providers.len());
        let mut routes: Vec<(String, Route)> = Vec::new();
        let mut route_index: HashMap<String, usize> = HashMap::new();
        let mut by_model: HashMap<String, Route> = HashMap::new();

        for cfg in file.providers {
            let provider = Provider::from_config(&cfg)?;
            let provider_index = providers.len();
            providers.push(provider);

            for (alias, model) in &cfg.models {
                let route = Route {
                    provider: provider_index,
                    model: model.clone(),
                    alias: alias.clone(),
                };
                if let Some(&index) = route_index.get(alias) {
                    // Как у Python: повторный псевдоним заменяет маршрут, но не порядок.
                    routes[index].1 = route.clone();
                } else {
                    route_index.insert(alias.clone(), routes.len());
                    routes.push((alias.clone(), route.clone()));
                }
                by_model.entry(model.clone()).or_insert(route);
            }
        }

        let find = |name: &str| {
            let name = strip_1m(name);
            route_index
                .get(name)
                .map(|&index| routes[index].1.clone())
                .or_else(|| by_model.get(name).cloned())
        };
        let default = file
            .default
            .as_deref()
            .and_then(find)
            .or_else(|| routes.first().map(|(_, route)| route.clone()));
        let backup = file.backup.as_deref().and_then(find);

        for provider in &providers {
            if provider.base_url.is_empty() {
                anyhow::bail!("provider {:?}: empty base_url", provider.id);
            }
        }

        Ok(Self {
            providers,
            routes,
            route_index,
            by_model,
            default,
            backup,
        })
    }

    /// Псевдоним, настоящий ID модели или модель по умолчанию.
    pub fn resolve(&self, requested: &str) -> Option<Route> {
        self.resolve_exact(requested)
            .or_else(|| self.default.clone())
    }

    /// Псевдоним или настоящий ID модели — без подстановки модели по умолчанию.
    pub fn resolve_exact(&self, requested: &str) -> Option<Route> {
        let name = strip_1m(requested);
        if let Some(&index) = self.route_index.get(name) {
            return Some(self.routes[index].1.clone());
        }
        self.by_model.get(name).cloned()
    }
}

impl Provider {
    pub fn from_config(cfg: &ProviderConfig) -> anyhow::Result<Self> {
        for (model, fields) in &cfg.model_extra_body {
            if let Some(key) = fields
                .keys()
                .find(|key| ctp_core::config::GATEWAY_FIELDS.contains(&key.as_str()))
            {
                anyhow::bail!(
                    "provider {:?}: model_extra_body of {model:?} sets {key:?}, which the gateway sets itself",
                    cfg.id
                );
            }
        }
        Ok(Self {
            id: cfg.id.clone(),
            name: cfg.name().to_string(),
            kind: if cfg.is_anthropic() {
                ProviderKind::Anthropic
            } else {
                ProviderKind::OpenAi
            },
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key().to_string(),
            headers: headers_for(cfg),
            // У Copilot chat completions лежит в корне адреса, без `/v1`.
            chat_completions_url: cfg.chat_completions_url.clone().or_else(|| {
                (account_kind(cfg) == Some(AccountKind::Copilot))
                    .then(|| format!("{}/chat/completions", cfg.base_url.trim_end_matches('/')))
            }),
            max_tokens_field: cfg.max_tokens_field.clone(),
            extra_body: cfg.extra_body.clone().unwrap_or_default(),
            model_body: cfg
                .model_extra_body
                .iter()
                .map(|(model, fields)| (strip_1m(model).trim().to_string(), fields.clone()))
                .collect(),
            // OpenCode отдаёт usage и `cached_tokens` в потоке только по просьбе.
            include_usage: cfg
                .include_usage
                .unwrap_or_else(|| on_host(&cfg.base_url, "opencode.ai")),
            max_effort: effort_level(cfg.max_effort.as_deref(), &cfg.id, "max_effort"),
            default_effort: effort_level(cfg.default_effort.as_deref(), &cfg.id, "default_effort"),
            session_header: session_header_for(cfg),
            account_kind: account_kind(cfg),
            account: None,
        })
    }

    /// Протокол для модели. У Copilot модели Claude — Anthropic Messages, остальные —
    /// chat completions (ADR-035).
    pub fn kind_for(&self, model: &str) -> ProviderKind {
        if self.account_kind == Some(AccountKind::Copilot)
            && model.trim().to_ascii_lowercase().starts_with("claude")
        {
            ProviderKind::Anthropic
        } else {
            self.kind
        }
    }

    /// ChatGPT по подписке отвечает только Responses API.
    pub fn uses_responses(&self) -> bool {
        self.account_kind == Some(AccountKind::ChatGpt)
    }

    /// Провайдер с действующим токеном входа на месте ключа; без входа — как есть.
    pub(crate) async fn signed(&self) -> Result<std::borrow::Cow<'_, Self>, Failure> {
        if self.account_kind.is_none() {
            return Ok(std::borrow::Cow::Borrowed(self));
        }
        let Some(account) = &self.account else {
            return Err(Failure::Status {
                status: 401,
                text: "not signed in to the provider".into(),
                retry_after: None,
                raw: None,
            });
        };
        let token = account.bearer().await.map_err(Failure::from)?;
        Ok(std::borrow::Cow::Owned(self.with_token(token)))
    }

    pub(crate) fn with_token(&self, token: String) -> Self {
        Self {
            api_key: token,
            ..self.clone()
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub router: ModelRouter,
    pub token: String,
    pub open_mode: bool,
    pub oauth_scope: String,
    pub debug_prompts: bool,
    pub clients: Clients,
    /// Выученные капризы моделей (`провайдер/модель` → упрощения запроса), см. `openai::adapt`.
    pub profiles: std::sync::Arc<crate::openai::adapt::Profiles>,
    /// Адрес браузерного загрузчика приложения (`ctp-app`), если шлюз запущен из него.
    pub browser: Option<String>,
    /// Окна моделей локальной Ollama из `/api/ps` (ADR-030).
    pub ollama: std::sync::Arc<crate::ollama::Windows>,
}

#[derive(Clone)]
pub struct Clients {
    pub json: reqwest::Client,
    pub stream: reqwest::Client,
}

impl Clients {
    pub fn new() -> anyhow::Result<Self> {
        // Свой User-Agent, а не reqwest: OpenCode Go и др. просят клиента представляться.
        let json = crate::proxy::apply(reqwest::Client::builder())
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(1800))
            .build()?;
        let stream = crate::proxy::apply(reqwest::Client::builder())
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(60))
            .read_timeout(Duration::from_secs(1800))
            .build()?;
        Ok(Self { json, stream })
    }
}

impl AppState {
    pub fn new(
        router: ModelRouter,
        token: String,
        open_mode: bool,
        oauth_scope: String,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            router,
            token,
            open_mode,
            oauth_scope,
            debug_prompts: false,
            clients: Clients::new()?,
            profiles: Default::default(),
            browser: None,
            ollama: Default::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctp_core::config::ProviderConfig;

    fn provider(id: &str, kind: &str, models: Vec<(&str, &str)>) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            name: Some(id.into()),
            kind: Some(kind.into()),
            base_url: format!("https://{id}.example/v1"),
            api_key: Some("sk-test".into()),
            models: models
                .into_iter()
                .map(|(a, m)| (a.to_string(), m.to_string()))
                .collect(),
            headers: BTreeMap::new(),
            chat_completions_url: None,
            max_tokens_field: None,
            extra_body: None,
            model_extra_body: Default::default(),
            include_usage: None,
            max_effort: None,
            default_effort: None,
            session_header: None,
            account: None,
        }
    }

    #[test]
    fn session_header_is_auto_for_opencode_and_configurable() {
        let header = |base: &str, set: Option<&str>| {
            let mut cfg = provider("p", "openai", vec![("a", "m")]);
            cfg.base_url = base.into();
            cfg.session_header = set.map(str::to_string);
            Provider::from_config(&cfg).unwrap().session_header
        };
        let go = "https://opencode.ai/inference/go/openai/v1";
        assert_eq!(header(go, None).as_deref(), Some("x-opencode-session"));
        assert_eq!(header(go, Some("OFF")), None);
        assert_eq!(header("https://notopencode.ai/v1", None), None);
        assert_eq!(
            header("https://api.example/v1", Some("X-Conv")).as_deref(),
            Some("x-conv")
        );

        let none = axum::http::HeaderMap::new();
        let legacy = serde_json::json!({"metadata": {"user_id": "user_ab_account__session_s-1"}});
        assert_eq!(session_id(&none, &legacy).as_deref(), Some("s-1"));
        assert_eq!(session_id(&none, &serde_json::json!({})), None);
        // Без ID от Claude — свежий ID, но заголовок всё равно уходит.
        let p = Provider::from_config(&{
            let mut cfg = provider("p", "openai", vec![("a", "m")]);
            cfg.base_url = go.into();
            cfg
        })
        .unwrap();
        let value = |id: Option<&str>| p.session_pair(id).unwrap().1.to_str().unwrap().to_string();
        assert!(value(None).starts_with("ses_"));
        assert_eq!(value(Some("s-2")), "s-2");
        // ID, который не годится в заголовок, заменяется свежим, а не теряется.
        assert!(value(Some("сессия")).starts_with("ses_"));
        assert!(value(Some("a\nb")).starts_with("ses_"));
        assert_eq!(header("https://api.example/v1", Some("X Conv")), None);
        // Свой заголовок в headers провайдера главнее автоматического.
        let mut own = p.clone();
        own.headers
            .insert("X-OpenCode-Session".into(), "fixed".into());
        assert!(own.session_pair(Some("s-2")).is_none());
    }

    #[test]
    fn opencode_and_openrouter_get_their_defaults_unless_set() {
        let with = |base: &str, edit: &dyn Fn(&mut ProviderConfig)| {
            let mut cfg = provider("p", "openai", vec![("a", "m")]);
            cfg.base_url = base.into();
            edit(&mut cfg);
            Provider::from_config(&cfg).unwrap()
        };
        let zen = "https://opencode.ai/zen/v1";
        let router = "https://openrouter.ai/api/v1";
        assert!(with(zen, &|_| {}).include_usage);
        assert!(!with(zen, &|cfg| cfg.include_usage = Some(false)).include_usage);
        assert!(!with(router, &|_| {}).include_usage);

        let p = with(router, &|_| {});
        assert_eq!(p.session_header.as_deref(), Some("x-session-id"));
        assert_eq!(
            p.headers["HTTP-Referer"],
            "https://github.com/d-ridelman/provider-gateway-for-claude"
        );
        assert_eq!(
            p.headers["X-OpenRouter-Title"],
            "Provider Gateway for Claude"
        );
        // Свои заголовки человека (и пустой — «не слать») главнее.
        let own = with(router, &|cfg| {
            cfg.headers.insert("x-title".into(), "Мой".into());
            cfg.headers.insert("http-referer".into(), String::new());
        });
        assert_eq!(own.headers.len(), 2);
        assert_eq!(own.headers["http-referer"], "");
        // Пустой не уходит и по OpenAI-пути.
        let sent = crate::openai::upstream_headers(&own, None);
        assert!(sent.get("http-referer").is_none(), "{sent:?}");
        assert_eq!(sent["x-title"], "Мой");
        // Чужие домены, похожие по имени, — без умолчаний.
        let other = with("https://notopenrouter.ai/v1", &|_| {});
        assert!(other.headers.is_empty() && other.session_header.is_none());
    }

    #[test]
    fn model_fields_cannot_take_the_gateways_own() {
        let mut cfg = provider("p", "openai", vec![("a", "m")]);
        let fields = |value: serde_json::Value| value.as_object().unwrap().clone();
        cfg.model_extra_body.insert(
            "m".into(),
            fields(serde_json::json!({"provider": {"sort": "price"}})),
        );
        assert!(Provider::from_config(&cfg).is_ok());
        cfg.model_extra_body
            .insert("m".into(), fields(serde_json::json!({"model": "other"})));
        let error = Provider::from_config(&cfg).err().unwrap().to_string();
        assert!(error.contains("\"model\""), "{error}");
    }

    #[test]
    fn reasoning_effort_is_opt_in_clamped_and_defaulted() {
        let with = |max: Option<&str>, default: Option<&str>| {
            let mut cfg = provider("p", "openai", vec![("a", "m")]);
            cfg.max_effort = max.map(str::to_string);
            cfg.default_effort = default.map(str::to_string);
            Provider::from_config(&cfg).unwrap()
        };
        let asked = |effort: &str| serde_json::json!({"output_config": {"effort": effort}});
        let none = serde_json::json!({});

        // Выключено: ничего не шлём, даже если Claude попросил.
        assert_eq!(
            with(None, Some("high")).reasoning_effort(&asked("max")),
            None
        );
        assert_eq!(
            with(Some("off"), None).reasoning_effort(&asked("max")),
            None
        );
        // Передаём как есть и обрезаем потолком.
        let up_to_high = with(Some("high"), None);
        assert_eq!(up_to_high.reasoning_effort(&asked("low")), Some("low"));
        assert_eq!(up_to_high.reasoning_effort(&asked("max")), Some("high"));
        assert_eq!(up_to_high.reasoning_effort(&asked("XHIGH")), Some("high"));
        // Без уровня в запросе — по умолчанию (тоже не выше потолка), иначе ничего.
        assert_eq!(up_to_high.reasoning_effort(&none), None);
        assert_eq!(
            with(Some("max"), Some("medium")).reasoning_effort(&none),
            Some("medium")
        );
        assert_eq!(
            with(Some("low"), Some("max")).reasoning_effort(&none),
            Some("low")
        );
        // Неизвестное значение в запросе — как отсутствующее.
        assert_eq!(
            with(Some("max"), Some("high")).reasoning_effort(&asked("turbo")),
            Some("high")
        );
        // Неизвестный потолок в конфиге — функция выключена.
        assert_eq!(
            with(Some("ultra"), None).reasoning_effort(&asked("low")),
            None
        );

        // Явное отключение рассуждения (`thinking.type = disabled` или `output_config.effort = none/off`)
        // не откатывается к `default_effort`.
        let opencode = with(Some("max"), Some("high"));
        assert_eq!(
            opencode.reasoning_effort(&serde_json::json!({"thinking": {"type": "disabled"}})),
            None
        );
        assert_eq!(
            opencode.reasoning_effort(&serde_json::json!({
                "thinking": {"type": " Disabled "},
                "output_config": {"effort": "high"}
            })),
            None
        );
        assert_eq!(opencode.reasoning_effort(&asked("none")), None);
        assert_eq!(opencode.reasoning_effort(&asked(" NONE ")), None);
        assert_eq!(opencode.reasoning_effort(&asked("off")), None);
        assert_eq!(opencode.reasoning_effort(&asked("Off")), None);
        assert_eq!(
            opencode.reasoning_effort(&serde_json::json!({
                "thinking": {"type": "adaptive"},
                "output_config": {"effort": "none"}
            })),
            None
        );
        assert_eq!(opencode.reasoning_effort(&asked("low")), Some("low"));
        assert_eq!(
            opencode.reasoning_effort(&serde_json::json!({"thinking": {"type": "adaptive"}})),
            Some("high")
        );

        // Ручной бюджет `thinking.type = enabled` учитывается при отсутствии `output_config.effort`.
        let budgeted = |tokens: i64| serde_json::json!({"thinking": {"type": "enabled", "budget_tokens": tokens}});
        assert_eq!(opencode.reasoning_effort(&budgeted(0)), None);
        assert_eq!(opencode.reasoning_effort(&budgeted(-1)), None);
        assert_eq!(opencode.reasoning_effort(&budgeted(1024)), Some("low"));
        assert_eq!(opencode.reasoning_effort(&budgeted(4096)), Some("low"));
        assert_eq!(opencode.reasoning_effort(&budgeted(10000)), Some("medium"));
        assert_eq!(opencode.reasoning_effort(&budgeted(16384)), Some("medium"));
        assert_eq!(opencode.reasoning_effort(&budgeted(20000)), Some("high"));
        assert_eq!(
            with(Some("low"), Some("high")).reasoning_effort(&budgeted(20000)),
            Some("low")
        );
        assert_eq!(
            opencode.reasoning_effort(&serde_json::json!({"thinking": {"type": "enabled"}})),
            Some("high")
        );
        assert_eq!(
            opencode.reasoning_effort(&serde_json::json!({
                "thinking": {"type": "enabled", "budget_tokens": 2048},
                "output_config": {"effort": "max"}
            })),
            Some("max")
        );

        // На Anthropic-пути `thinking.type = enabled` без `output_config.effort` не получает синтетический `effort`.
        assert_eq!(opencode.anthropic_effort(&budgeted(2048)), None);
        assert_eq!(
            with(Some("high"), Some("medium")).anthropic_effort(&serde_json::json!({
                "thinking": {"type": "enabled", "budget_tokens": 2048},
                "output_config": {"effort": "max"}
            })),
            Some("high")
        );
        assert_eq!(
            opencode.anthropic_effort(&serde_json::json!({"thinking": {"type": "disabled"}})),
            None
        );
        assert_eq!(opencode.anthropic_effort(&none), Some("high"));
    }

    #[test]
    fn routes_by_alias_model_and_default() {
        let router = ModelRouter::new(ProvidersFile {
            default: Some("claude-openai-80673633".into()),
            backup: None,
            providers: vec![
                provider(
                    "openai",
                    "openai",
                    vec![("claude-openai-80673633", "gpt-5.2")],
                ),
                provider(
                    "anthropic",
                    "anthropic",
                    vec![("claude-anthropic-18183586", "claude-sonnet-4-5")],
                ),
            ],
        })
        .unwrap();

        let alias = router.resolve("claude-openai-80673633[1m]").unwrap();
        assert_eq!(alias.model, "gpt-5.2");
        let real = router.resolve("claude-sonnet-4-5").unwrap();
        assert_eq!(real.provider, 1);
        let unknown = router.resolve("claude-haiku-4-5").unwrap();
        assert_eq!(unknown.model, "gpt-5.2");
        assert!(router.resolve_exact("claude-haiku-4-5").is_none());
    }

    #[test]
    fn urls_are_stable() {
        let p = Provider {
            id: "x".into(),
            name: "X".into(),
            kind: ProviderKind::OpenAi,
            base_url: "https://host/v1".into(),
            api_key: String::new(),
            headers: BTreeMap::new(),
            chat_completions_url: None,
            max_tokens_field: None,
            extra_body: Default::default(),
            model_body: Default::default(),
            include_usage: false,
            max_effort: None,
            default_effort: None,
            session_header: None,
            account_kind: None,
            account: None,
        };
        assert_eq!(p.chat_url(), "https://host/v1/chat/completions");
        assert_eq!(
            p.anthropic_url("/messages", Some("beta=true")),
            "https://host/v1/messages?beta=true"
        );

        let gemini = Provider {
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            ..p.clone()
        };
        assert_eq!(
            gemini.chat_url(),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );

        let bare = Provider {
            base_url: "https://api.deepseek.com".into(),
            ..p
        };
        assert_eq!(
            bare.chat_url(),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(bare.models_url(), "https://api.deepseek.com/v1/models");
        assert_eq!(
            gemini.models_url(),
            "https://generativelanguage.googleapis.com/v1beta/openai/models"
        );

        let azure = Provider {
            chat_completions_url: Some("https://az/openai/deployments/x/chat/completions".into()),
            ..bare.clone()
        };
        assert_eq!(azure.models_url(), "https://az/openai/deployments/x/models");

        let anthropic = Provider {
            kind: ProviderKind::Anthropic,
            base_url: "https://api.anthropic.com".into(),
            ..bare
        };
        assert_eq!(
            anthropic.models_url(),
            "https://api.anthropic.com/v1/models"
        );
    }
}
