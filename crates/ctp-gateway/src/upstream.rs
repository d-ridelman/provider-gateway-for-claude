use crate::error;
use crate::passthrough::bytes_response;
use crate::state::Provider;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;

/// Отказ провайдера до первого байта ответа. Вид отказа нужен обработчику, чтобы решить,
/// повторять ли запрос у запасной модели (ADR-023), а собранный `Response` для этого не годится:
/// в нём статус уже переписан классификацией.
pub(crate) enum Failure {
    Network(String),
    Status {
        status: u16,
        text: String,
        retry_after: Option<String>,
        /// Ответ как есть, если сквозной путь сегодня отдал бы его байтами.
        raw: Option<Box<Raw>>,
    },
    /// `2xx`, тело которого не прочиталось: провайдер отвечает, но ответом не является.
    Body(String),
}

/// Текст сетевого сбоя для клиента. У reqwest верхний текст — «error sending request for url»,
/// суть — в самой глубокой причине (отказ в подключении, сертификат). Локальной Ollama, к
/// которой не подключиться, — что сделать.
pub(crate) fn network_text(exc: &reqwest::Error, provider: &Provider) -> String {
    let mut cause: &dyn std::error::Error = exc;
    while let Some(next) = cause.source() {
        cause = next;
    }
    let (top, deep) = (exc.to_string(), cause.to_string());
    let text = if deep == top {
        top
    } else {
        format!("{top}: {deep}")
    };
    if exc.is_connect() && crate::ollama::is_default_local(&provider.base_url) {
        format!("{text}. Ollama is not running: open the Ollama app or run `ollama serve`")
    } else {
        text
    }
}

pub(crate) struct Raw {
    pub status: u16,
    pub content_type: String,
    pub payload: Bytes,
    pub headers: HeaderMap,
}

impl Failure {
    /// Повторяем у запасной: сеть, таймаут, 402, 429, 5xx (после классификации) или
    /// непрочитанное тело. Отказы запроса (400, 401, 403, 404, 413, 422) — не повторяем.
    pub(crate) fn retryable(&self) -> bool {
        match self {
            Self::Network(_) | Self::Body(_) => true,
            Self::Status { status, text, .. } => {
                matches!(error::classify(*status, text, "").0, 402 | 429 | 500..=599)
            }
        }
    }

    /// Короткая причина для журнала: без текста провайдера, значит и без ключа.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Network(_) => "network".into(),
            Self::Body(_) => "unreadable body".into(),
            Self::Status { status, text, .. } => {
                format!("status {}", error::classify(*status, text, "").0)
            }
        }
    }

    /// Без токена входа: он не в конфиге, `response` его не знает и вырезать не сможет.
    pub(crate) fn without(self, secret: &str) -> Self {
        match self {
            Self::Network(text) => Self::Network(error::without_secret(&text, secret)),
            Self::Body(text) => Self::Body(error::without_secret(&text, secret)),
            Self::Status {
                status,
                text,
                retry_after,
                raw,
            } => Self::Status {
                status,
                text: error::without_secret(&text, secret),
                retry_after,
                raw: raw.map(|raw| {
                    Box::new(Raw {
                        payload: error::without_secret_bytes(&raw.payload, secret).into(),
                        ..*raw
                    })
                }),
            },
        }
    }

    /// Ответ клиенту, когда запасной нет или не помогла и она: отказ основной целиком,
    /// как без запасной.
    pub(crate) fn response(self, provider: &Provider) -> Response {
        match self {
            Self::Network(text) => error::anthropic_error(502, "api_error", text),
            Self::Body(text) => error::anthropic_error(502, "api_error", text),
            Self::Status {
                status,
                text,
                retry_after,
                raw,
            } => {
                // Вход отозван: совет войти в PGC, а не `/login` Claude Code (ADR-035).
                let signed_out = provider.account_kind.is_some() && status == 401;
                if let Some(raw) = raw.filter(|_| !signed_out) {
                    let mut response = bytes_response(raw.status, &raw.content_type, raw.payload);
                    response.headers_mut().extend(raw.headers);
                    return response;
                }
                let (code, kind, mut message) = error::classify(status, &text, &provider.api_key);
                if signed_out {
                    message.push_str(SIGN_IN_AGAIN);
                }
                let mut response = error::anthropic_error(code, kind, message);
                if let Some(value) = retry_after
                    && let Ok(value) = HeaderValue::from_str(&value)
                {
                    response.headers_mut().insert("retry-after", value);
                } else if code == 429 && error::no_retry(&text) {
                    // Окно подписки без времени сброса: повтор через секунды не пройдёт.
                    response
                        .headers_mut()
                        .insert("x-should-retry", HeaderValue::from_static("false"));
                }
                response
            }
        }
    }
}

pub(crate) const SIGN_IN_AGAIN: &str =
    ". Sign in again in Provider Gateway for Claude: open the provider and press Sign in";

impl From<crate::account::Refused> for Failure {
    fn from(refused: crate::account::Refused) -> Self {
        match refused {
            crate::account::Refused::SignIn(text) => Self::Status {
                status: 401,
                text,
                retry_after: None,
                raw: None,
            },
            crate::account::Refused::Network(text) => Self::Network(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_refused_connection_names_its_cause_and_local_ollama_gets_a_hint() {
        // Порт 1 на loopback закрыт: настоящий отказ в подключении, без сети и прокси.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let exc = client.get("http://127.0.0.1:1/").send().await.unwrap_err();
        let provider = |url: &str| {
            let cfg = serde_json::from_value(
                serde_json::json!({"id": "p", "base_url": url, "models": {"a": "m"}}),
            )
            .unwrap();
            Provider::from_config(&cfg).unwrap()
        };
        let top = exc.to_string();
        let other = network_text(&exc, &provider("http://127.0.0.1:1234/v1"));
        assert!(other.starts_with(&format!("{top}: ")), "{other}");
        assert!(!other.contains("ollama serve"), "{other}");
        let ollama = network_text(&exc, &provider("http://127.0.0.1:11434/v1"));
        assert!(ollama.ends_with("run `ollama serve`"), "{ollama}");
    }
}
