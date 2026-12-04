//! Окно локальной Ollama (ADR-030). Ollama молча обрезает разговор длиннее окна модели и
//! отвечает 200: без GPU окно — 4096 токенов, задать его на OpenAI- и Anthropic-путях нельзя.
//! Шлюз узнаёт окно загруженной модели из `/api/ps` и не отправляет запрос, который в него
//! не влезет. Ollama — локальный провайдер, который на `/api/ps` отвечает списком моделей.

use crate::state::{AppState, Provider};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Сколько живёт ответ `/api/ps` с нужной моделью: окно меняется только с перезагрузкой модели.
const FRESH: Duration = Duration::from_secs(60);
/// Сколько помним, что по адресу не Ollama (LM Studio, llama.cpp): не спрашиваем каждый запрос.
const NOT_OLLAMA: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(2);
/// Порт Ollama по умолчанию: подсказка «запустите Ollama», когда к нему не подключиться.
const DEFAULT_PORT: u16 = 11434;

struct Seen {
    at: Instant,
    /// `None` — по адресу не Ollama; иначе окна загруженных моделей.
    windows: Option<HashMap<String, u64>>,
}

#[derive(Default)]
pub struct Windows(Mutex<HashMap<String, Seen>>);

/// `scheme://host:port` провайдера на этом компьютере (loopback), иначе `None`.
pub fn local_root(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let local = bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !local {
        return None;
    }
    let port = url.port_or_known_default()?;
    Some(format!("{}://{host}:{port}", url.scheme()))
}

/// Провайдер — локальная Ollama на своём порту по умолчанию (для подсказки при отказе связи).
pub fn is_default_local(base_url: &str) -> bool {
    local_root(base_url).is_some_and(|root| root.ends_with(&format!(":{DEFAULT_PORT}")))
}

/// Окна загруженных моделей из ответа `/api/ps`: имя → `context_length`. Не список моделей —
/// `None` (это не Ollama).
pub fn parse_ps(text: &str) -> Option<HashMap<String, u64>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let models = value.get("models")?.as_array()?;
    let mut windows = HashMap::new();
    for model in models {
        let Some(window) = model.get("context_length").and_then(Value::as_u64) else {
            continue;
        };
        for key in ["name", "model"] {
            if let Some(name) = model.get(key).and_then(Value::as_str) {
                windows.insert(name.to_string(), window);
            }
        }
    }
    Some(windows)
}

/// Окно модели по имени: `qwen3` у Ollama — это `qwen3:latest`.
fn lookup(windows: &HashMap<String, u64>, model: &str) -> Option<u64> {
    windows
        .get(model)
        .or_else(|| {
            (!model.contains(':'))
                .then(|| windows.get(&format!("{model}:latest")))
                .flatten()
        })
        .copied()
}

/// `/api/ps` по адресу. `Err` — сервер не ответил (выключен, занят); `Ok(None)` — ответил, но
/// это не Ollama; `Ok(Some)` — окна загруженных моделей.
async fn fetch(client: &reqwest::Client, root: &str) -> Result<Option<HashMap<String, u64>>, ()> {
    let response = client
        .get(format!("{root}/api/ps"))
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let text = response.text().await.map_err(|_| ())?;
    Ok(parse_ps(&text))
}

/// Окно модели, если провайдер — локальная Ollama и модель была загружена. Не ответила за 2 с —
/// окно из памяти; памяти нет — запрос уходит без проверки, как раньше. `recheck` — спросить
/// `/api/ps`, даже если ответ свежий: перед отказом окно могло вырасти (подняли и перезапустили).
pub async fn window(
    state: &AppState,
    provider: &Provider,
    model: &str,
    recheck: bool,
) -> Option<u64> {
    let root = local_root(&provider.base_url)?;
    if !recheck {
        let seen = state.ollama.0.lock().unwrap();
        if let Some(seen) = seen.get(&root) {
            match &seen.windows {
                None if seen.at.elapsed() < NOT_OLLAMA => return None,
                Some(windows) if seen.at.elapsed() < FRESH => {
                    if let Some(window) = lookup(windows, model) {
                        return Some(window);
                    }
                }
                _ => {}
            }
        }
    }
    let fetched = fetch(&state.clients.json, &root).await;
    let mut seen = state.ollama.0.lock().unwrap();
    let remembered = seen
        .get(&root)
        .and_then(|old| old.windows.as_ref())
        .map(|windows| lookup(windows, model));
    let fresh = match (fetched, remembered) {
        (Ok(Some(fresh)), _) => fresh,
        // Ollama здесь уже отвечала, а сейчас не ответила за 2 с или ответила не списком (занята
        // субагентами, грузит модель): окна моделей прежние, проверка идёт по ним.
        (_, Some(window)) => return window,
        // Не ответил вовсе (выключен) — не запоминаем: проверка заработает со следующим.
        (Err(()), None) => return None,
        (Ok(None), None) => {
            seen.insert(
                root,
                Seen {
                    at: Instant::now(),
                    windows: None,
                },
            );
            return None;
        }
    };
    // Модель после 5 минут простоя выгружается и пропадает из `/api/ps`, а загрузится снова с
    // тем же окном: прежние окна остаются, новые их заменяют.
    let mut windows = seen
        .remove(&root)
        .and_then(|old| old.windows)
        .unwrap_or_default();
    windows.extend(fresh);
    let window = lookup(&windows, model);
    seen.insert(
        root,
        Seen {
            at: Instant::now(),
            windows: Some(windows),
        },
    );
    window
}

/// Окно модели у локальной Ollama по адресу провайдера — для «Проверить» в окне PGC.
pub async fn loaded_window(base_url: &str, model: &str) -> Option<u64> {
    let root = local_root(base_url)?;
    let client = crate::proxy::apply(reqwest::Client::builder())
        .build()
        .ok()?;
    lookup(&fetch(&client, &root).await.ok()??, model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_providers_are_local() {
        assert_eq!(
            local_root("http://127.0.0.1:11434/v1").as_deref(),
            Some("http://127.0.0.1:11434")
        );
        assert_eq!(
            local_root("http://localhost:1234/v1").as_deref(),
            Some("http://localhost:1234")
        );
        assert_eq!(
            local_root("http://[::1]:11434").as_deref(),
            Some("http://[::1]:11434")
        );
        assert_eq!(local_root("https://ollama.com/v1"), None);
        assert_eq!(local_root("http://localhost.example.com:11434/v1"), None);
        assert!(is_default_local("http://127.0.0.1:11434/v1"));
        assert!(!is_default_local("http://127.0.0.1:1234/v1"));
    }

    #[test]
    fn windows_come_from_api_ps_and_latest_is_implied() {
        let windows = parse_ps(
            r#"{"models":[{"name":"qwen3:0.6b","model":"qwen3:0.6b","context_length":4096},
                {"name":"llama3:latest","model":"llama3:latest","context_length":32768},
                {"name":"no-window"}]}"#,
        )
        .unwrap();
        assert_eq!(lookup(&windows, "qwen3:0.6b"), Some(4096));
        assert_eq!(lookup(&windows, "llama3"), Some(32768));
        assert_eq!(lookup(&windows, "no-window"), None);
        assert_eq!(lookup(&windows, "qwen3"), None);
        // Не Ollama: 404 от LM Studio или чужой JSON.
        assert!(parse_ps(r#"{"error":"not found"}"#).is_none());
        assert!(parse_ps("<html>").is_none());
        assert!(parse_ps(r#"{"models":[]}"#).unwrap().is_empty());
    }
}
