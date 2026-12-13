use axum::body::Body;
use axum::http::{Request, StatusCode};
use ctp_core::config::ProvidersFile;
use ctp_gateway::{app, state::AppState, state::ModelRouter};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn state_with(base_url: &str, kind: &str, model: &str) -> AppState {
    let config = json!({
        "providers": [{
            "id": "p",
            "name": "P",
            "type": kind,
            "base_url": base_url,
            "api_key": "sk-upstream",
            "models": {"claude-p-00000000": model}
        }]
    });
    let file: ProvidersFile = serde_json::from_value(config).unwrap();
    let router = ModelRouter::new(file).unwrap();
    AppState::new(router, "local-token".into(), false, "user:inference".into()).unwrap()
}

fn post_messages(body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", "local-token")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn text_body(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Requests to the model, without the gateway's `GET /api/ps`: a mock on 127.0.0.1 is a local
/// provider, and the gateway first asks whether it is Ollama (ADR-030).
async fn posts(server: &MockServer) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() != "/api/ps")
        .collect()
}

#[tokio::test]
async fn non_stream_openai_is_translated() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer sk-upstream"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3}
        })))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["type"], "message");
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["content"][0]["text"], "hello");
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["usage"]["input_tokens"], 7);
}

#[tokio::test]
async fn stream_openai_becomes_anthropic_sse() {
    let upstream = MockServer::start().await;
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse, "text/event-stream"),
        )
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let body = text_body(response).await;
    // Порядок событий — контракт Claude (rules/gateway.md), а не только их наличие.
    let order = |name: &str| {
        let needle = format!("event: {name}");
        body.lines()
            .position(|line| line == needle)
            .unwrap_or_else(|| panic!("нет события {name}:\n{body}"))
    };
    assert!(order("message_start") < order("content_block_start"));
    assert!(order("content_block_start") < order("content_block_delta"));
    assert!(order("content_block_delta") < order("content_block_stop"));
    assert!(order("content_block_stop") < order("message_delta"));
    assert!(order("message_delta") < order("message_stop"));
    assert!(body.contains("\"type\":\"text_delta\""));
    assert!(body.contains("\"text\":\"he\""));
    assert!(body.contains("\"text\":\"llo\""));
    assert!(body.contains("\"stop_reason\":\"end_turn\""));
}

#[tokio::test]
async fn a_provider_that_ignores_stream_gets_a_whole_sse_message() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3}
        })))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let body = text_body(response).await;
    assert!(body.starts_with("event: message_start"), "{body}");
    assert!(body.contains("\"text\":\"hello\""));
    assert!(
        body.trim_end()
            .ends_with("data: {\"type\":\"message_stop\"}"),
        "{body}"
    );
}

#[tokio::test]
async fn probe_is_answered_without_upstream() {
    let state = state_with("http://127.0.0.1:9", "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "."}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["content"][0]["text"], ".");
    assert_eq!(body["stop_reason"], "max_tokens");
}

#[tokio::test]
async fn anthropic_provider_passes_body_through() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-upstream"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_x",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "content": [{"type": "text", "text": "passthrough"}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "anthropic", "claude-sonnet-4-5");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["content"][0]["text"], "passthrough");
}

#[tokio::test]
async fn auth_is_enforced() {
    let upstream = MockServer::start().await;
    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "model": "claude-p-00000000",
                "max_tokens": 8,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = json_body(response).await;
    assert_eq!(body["type"], "error");

    // `/v1/models` проверяет токен сам, а не middleware: у него свой тест.
    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/models")
        .body(Body::empty())
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn stream_openai_tool_call_becomes_tool_use_block() {
    let upstream = MockServer::start().await;
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse, "text/event-stream"),
        )
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "stream": true,
            "messages": [{"role": "user", "content": "read a.txt"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = text_body(response).await;
    assert!(body.contains("\"type\":\"tool_use\""));
    assert!(body.contains("\"id\":\"call_1\""));
    assert!(body.contains("\"name\":\"read\""));
    assert!(body.contains("\"partial_json\":\"{\\\"path\\\":\\\"a.txt\\\"}\""));
    assert!(body.contains("\"stop_reason\":\"tool_use\""));
}

#[tokio::test]
async fn anthropic_stream_passes_raw_sse() {
    let upstream = MockServer::start().await;
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_x\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"raw\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-upstream"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse, "text/event-stream"),
        )
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "anthropic", "claude-sonnet-4-5");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = text_body(response).await;
    assert!(body.contains("event: message_start"));
    assert!(body.contains("\"text\":\"raw\""));
    assert!(body.contains("event: message_stop"));
}

#[tokio::test]
async fn retries_once_with_smaller_max_tokens() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "message": "max_tokens: 4096 is greater than the maximum allowed 1024",
                "type": "invalid_request_error"
            }
        })))
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-2",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1}
        })))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["content"][0]["text"], "ok");
    // Повтор уходит именно с уменьшенным пределом, а не с теми же 4096.
    let requests = posts(&upstream).await;
    assert_eq!(requests.len(), 2);
    let limit = |body: &[u8]| {
        let value: Value = serde_json::from_slice(body).unwrap();
        value
            .get("max_completion_tokens")
            .or_else(|| value.get("max_tokens"))
            .and_then(Value::as_u64)
    };
    assert_eq!(limit(&requests[0].body), Some(4096));
    assert_eq!(limit(&requests[1].body), Some(1024));
}

#[tokio::test]
async fn anthropic_passthrough_keeps_headers_and_body() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-upstream"))
        .and(header("anthropic-beta", "context-1m-2025-08-07"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_x",
            "type": "message",
            "role": "assistant",
            "model": "claude-test",
            "content": [{"type": "thinking", "thinking": "pondering"}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": 5, "output_tokens": 3}
        })))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "anthropic", "claude-test");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", "local-token")
        .header("anthropic-beta", "context-1m-2025-08-07")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "model": "claude-p-00000000",
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["content"][0]["type"], "thinking");
    assert_eq!(body["content"][0]["thinking"], "pondering");

    let requests = posts(&upstream).await;
    let last = requests.last().unwrap();
    assert_eq!(last.headers.get("anthropic-version").unwrap(), "2023-06-01");
    assert_eq!(
        last.headers.get("anthropic-beta").unwrap(),
        "context-1m-2025-08-07"
    );
    let sent: Value = serde_json::from_slice(&last.body).unwrap();
    assert_eq!(sent["model"], "claude-test");
    assert_eq!(sent["stream"], false);
}

#[tokio::test]
async fn anthropic_count_tokens_uses_upstream_counter() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .and(header("x-api-key", "sk-upstream"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 4242})))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "anthropic", "claude-test");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages/count_tokens")
        .header("x-api-key", "local-token")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "model": "claude-p-00000000",
                "messages": [{"role": "user", "content": "x"}]
            })
            .to_string(),
        ))
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["input_tokens"], 4242);
}

#[tokio::test]
async fn anthropic_without_count_tokens_gets_the_local_estimate() {
    // A provider with an Anthropic-style endpoint but no counter answers 404: Claude must still
    // get a number, as it does when the provider is unreachable.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "anthropic", "claude-test");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages/count_tokens")
        .header("x-api-key", "local-token")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "model": "claude-p-00000000",
                "messages": [{"role": "user", "content": "x"}]
            })
            .to_string(),
        ))
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(json_body(response).await["input_tokens"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn anthropic_error_body_does_not_carry_the_upstream_key() {
    // Some providers and proxies echo the key in their 401 text; the OpenAI path cuts it out,
    // the passthrough must too (the text lands in Claude's window and its transcript).
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "type": "error",
            "error": {"type": "authentication_error", "message": "invalid x-api-key: sk-upstream"}
        })))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "anthropic", "claude-test");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let text = text_body(response).await;
    assert!(!text.contains("sk-upstream"), "{text}");
    assert!(text.contains("authentication_error"), "{text}");
}

#[tokio::test]
async fn anthropic_error_body_that_is_not_utf8_keeps_its_bytes_but_loses_the_key() {
    // A proxy's HTML page in cp1251 that repeats the key: the key goes, the other bytes stay.
    let upstream = MockServer::start().await;
    let mut body: Vec<u8> = vec![0xCF, 0xF0, 0xEE, 0xEA, 0xF1, 0xE8];
    body.extend_from_slice(b" key sk-upstream ");
    body.extend_from_slice(&[0xCF, 0xF0]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(502).set_body_raw(body.clone(), "text/html"))
        .mount(&upstream)
        .await;
    let state = state_with(&upstream.uri(), "anthropic", "claude-test");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let sent = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    let mut expected: Vec<u8> = vec![0xCF, 0xF0, 0xEE, 0xEA, 0xF1, 0xE8];
    expected.extend_from_slice(" key … ".as_bytes());
    expected.extend_from_slice(&[0xCF, 0xF0]);
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn openai_count_tokens_is_local() {
    let state = state_with("http://127.0.0.1:9", "openai", "gpt-5.2");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages/count_tokens")
        .header("x-api-key", "local-token")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "model": "claude-p-00000000",
                "messages": [{"role": "user", "content": "hello"}]
            })
            .to_string(),
        ))
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert!(body["input_tokens"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn tools_are_forwarded_to_openai() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-3",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1}
        })))
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "tools": [{
                "name": "ping",
                "description": "ping",
                "input_schema": {"type": "object", "properties": {}}
            }],
            "messages": [{"role": "user", "content": "ping"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let requests = posts(&upstream).await;
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["tools"][0]["type"], "function");
    assert_eq!(sent["tools"][0]["function"]["name"], "ping");
}

#[tokio::test]
async fn rate_limit_response_keeps_retry_after() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .set_body_json(json!({"error": {"message": "rate limited"}})),
        )
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers().get("retry-after").unwrap(), "7");
    let body = json_body(response).await;
    assert_eq!(body["error"]["message"], "rate limited");
}

#[tokio::test]
async fn models_list_aliases() {
    let upstream = MockServer::start().await;
    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/models")
        .header("x-api-key", "local-token")
        .body(Body::empty())
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["data"][0]["id"], "claude-p-00000000");
    assert_eq!(body["has_more"], false);
}

fn provider_from(value: Value) -> ctp_gateway::state::Provider {
    let cfg: ctp_core::config::ProviderConfig = serde_json::from_value(value).unwrap();
    ctp_gateway::state::Provider::from_config(&cfg).unwrap()
}

#[tokio::test]
async fn probe_lists_openai_models_with_bearer() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", "Bearer sk-upstream"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [{"id": "gpt-5.2"}, {"id": "deepseek-v4"}]
        })))
        .mount(&upstream)
        .await;

    let provider = provider_from(json!({
        "id": "p", "type": "openai", "base_url": format!("{}/v1", upstream.uri()),
        "api_key": "sk-upstream"
    }));
    let models = ctp_gateway::probe::list_models(&provider).await.unwrap();
    assert_eq!(models.ids, vec!["deepseek-v4", "gpt-5.2"]);
}

#[tokio::test]
async fn probe_lists_anthropic_models_with_limit_and_key() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(wiremock::matchers::query_param("limit", "1000"))
        .and(header("x-api-key", "sk-ant-x"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": [{"id": "claude-sonnet-4-5", "type": "model"}]})),
        )
        .mount(&upstream)
        .await;

    let provider = provider_from(json!({
        "id": "a", "type": "anthropic", "base_url": upstream.uri(), "api_key": "sk-ant-x"
    }));
    let models = ctp_gateway::probe::list_models(&provider).await.unwrap();
    assert_eq!(models.ids, vec!["claude-sonnet-4-5"]);
}

#[tokio::test]
async fn probe_reports_auth_error_without_leaking_key() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": "Incorrect API key provided: sk-wrongkey123", "type": "invalid_request_error"}
        })))
        .mount(&upstream)
        .await;

    let provider = provider_from(json!({
        "id": "p", "type": "openai", "base_url": upstream.uri(), "api_key": "sk-wrongkey123"
    }));
    let error = ctp_gateway::probe::list_models(&provider)
        .await
        .unwrap_err();
    assert!(error.starts_with("HTTP 401"), "{error}");
    assert!(!error.contains("sk-wrongkey123"), "{error}");
}

#[tokio::test]
async fn chat_check_goes_to_provider_not_local_probe() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "OK"},
                         "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "p", "type": "openai", "base_url": upstream.uri(), "api_key": "k",
        "models": {"claude-p-00000000": "gpt-5.2"}
    }]}))
    .unwrap();
    let reply = ctp_gateway::probe::chat_check(file, "claude-p-00000000", None)
        .await
        .unwrap();
    assert_eq!(reply, "OK");
}

#[tokio::test]
async fn chat_check_returns_provider_error() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"message": "model gpt-x does not exist"}
        })))
        .mount(&upstream)
        .await;

    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "p", "type": "openai", "base_url": upstream.uri(),
        "models": {"claude-p-00000000": "gpt-x"}
    }]}))
    .unwrap();
    let error = ctp_gateway::probe::chat_check(file, "claude-p-00000000", None)
        .await
        .unwrap_err();
    assert_eq!(error, "HTTP 404: model gpt-x does not exist");
}

const ODD_KEY: &str = "sk-abcdef+ghi/jkl";

#[tokio::test]
async fn list_models_never_leaks_part_of_an_odd_key() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", "Bearer sk-abcdef+ghi/jkl"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": format!("Incorrect API key provided: {ODD_KEY}")}
        })))
        .mount(&upstream)
        .await;
    let provider = provider_from(json!({
        "id": "p", "type": "openai", "base_url": upstream.uri(), "api_key": ODD_KEY
    }));
    let error = ctp_gateway::probe::list_models(&provider)
        .await
        .unwrap_err();
    assert!(
        !error.contains("ghi/jkl") && !error.contains("abcdef"),
        "{error}"
    );

    // HTML вместо JSON, ключ на границе 200-символьной выдержки.
    let html = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(format!("<html>{}{ODD_KEY}</html>", "x".repeat(185))),
        )
        .mount(&html)
        .await;
    let provider = provider_from(json!({
        "id": "p", "type": "openai", "base_url": html.uri(), "api_key": ODD_KEY
    }));
    let error = ctp_gateway::probe::list_models(&provider)
        .await
        .unwrap_err();
    assert!(
        !error.contains("sk-abc") && !error.contains("ghi/"),
        "{error}"
    );

    // PHP и прочие экранируют `/` в JSON: сырой текст ключ целиком не содержит.
    let escaped = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(401).set_body_raw(
            r#"{"error":{"message":"Incorrect API key provided: sk-abcdef+ghi\/jkl"}}"#,
            "application/json",
        ))
        .mount(&escaped)
        .await;
    let provider = provider_from(json!({
        "id": "p", "type": "openai", "base_url": escaped.uri(), "api_key": ODD_KEY
    }));
    let error = ctp_gateway::probe::list_models(&provider)
        .await
        .unwrap_err();
    assert!(error.starts_with("HTTP 401"), "{error}");
    assert!(
        !error.contains("ghi") && !error.contains("abcdef"),
        "{error}"
    );
}

#[tokio::test]
async fn openai_error_path_never_leaks_part_of_an_odd_key() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": format!("Incorrect API key provided: {ODD_KEY}")}
        })))
        .mount(&upstream)
        .await;
    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "p", "type": "openai", "base_url": upstream.uri(), "api_key": ODD_KEY,
        "models": {"claude-p-00000000": "gpt-5.2"}
    }]}))
    .unwrap();
    let error = ctp_gateway::probe::chat_check(file, "claude-p-00000000", None)
        .await
        .unwrap_err();
    assert!(error.starts_with("HTTP 401"), "{error}");
    assert!(
        !error.contains("ghi/jkl") && !error.contains("abcdef"),
        "{error}"
    );
}

#[tokio::test]
async fn probe_explains_connection_refused() {
    // Порт 9 (discard) на локальной машине закрыт.
    let provider = provider_from(json!({
        "id": "p", "type": "openai", "base_url": "http://127.0.0.1:9/v1", "api_key": "k"
    }));
    let error = ctp_gateway::probe::list_models(&provider)
        .await
        .unwrap_err();
    assert!(error.contains("could not connect"), "{error}");
}

#[tokio::test]
async fn chat_check_scrubs_echoed_key_of_any_shape() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "type": "error",
            "error": {"type": "authentication_error", "message": "invalid x-api-key AIzaSyEchoedKey42"}
        })))
        .mount(&upstream)
        .await;

    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "a", "type": "anthropic", "base_url": upstream.uri(),
        "api_key": "AIzaSyEchoedKey42",
        "models": {"claude-a-00000000": "claude-sonnet-4-5"}
    }]}))
    .unwrap();
    let error = ctp_gateway::probe::chat_check(file, "claude-a-00000000", None)
        .await
        .unwrap_err();
    assert!(error.starts_with("HTTP 401"), "{error}");
    assert!(!error.contains("AIzaSyEchoedKey42"), "{error}");
}

#[tokio::test]
async fn anthropic_effort_is_clamped_and_defaulted_in_output_config() {
    let upstream = MockServer::start().await;
    let reply = json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-6",
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
        "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}
    });
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(wiremock::matchers::body_partial_json(
            json!({"output_config": {"effort": "high"}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply.clone()))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(wiremock::matchers::body_partial_json(
            json!({"output_config": {"effort": "medium"}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
        .expect(1)
        .mount(&upstream)
        .await;

    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "a", "type": "anthropic", "base_url": upstream.uri(), "api_key": "k",
        "models": {"claude-a-00000000": "claude-sonnet-4-6"},
        "max_effort": "high", "default_effort": "medium"
    }]}))
    .unwrap();
    let state = AppState::new(
        ModelRouter::new(file).unwrap(),
        "local-token".into(),
        false,
        "user:inference".into(),
    )
    .unwrap();
    let ask = |extra: Value| {
        let mut body = json!({
            "model": "claude-a-00000000", "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        post_messages(body)
    };
    // max → обрезано до потолка high; без уровня → medium по умолчанию.
    let over = app(state.clone())
        .oneshot(ask(json!({"output_config": {"effort": "max"}})))
        .await
        .unwrap();
    assert_eq!(over.status(), StatusCode::OK);
    let none = app(state).oneshot(ask(json!({}))).await.unwrap();
    assert_eq!(none.status(), StatusCode::OK);
}

#[tokio::test]
async fn anthropic_passthrough_skips_default_effort_when_disabled_or_manual_budget() {
    let upstream = MockServer::start().await;
    let reply = json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-6",
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
        "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}
    });
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
        .expect(3)
        .mount(&upstream)
        .await;

    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "a", "type": "anthropic", "base_url": upstream.uri(), "api_key": "k",
        "models": {"claude-a-00000000": "claude-sonnet-4-6"},
        "max_effort": "high", "default_effort": "medium"
    }]}))
    .unwrap();
    let state = AppState::new(
        ModelRouter::new(file).unwrap(),
        "local-token".into(),
        false,
        "user:inference".into(),
    )
    .unwrap();
    let ask = |extra: Value| {
        let mut body = json!({
            "model": "claude-a-00000000", "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        post_messages(body)
    };
    for payload in [
        json!({"thinking": {"type": "disabled"}}),
        json!({"output_config": {"effort": "none"}}),
        json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}),
    ] {
        let resp = app(state.clone()).oneshot(ask(payload)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let sent = posts(&upstream).await;
    assert_eq!(sent.len(), 3);
    let disabled_body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert!(disabled_body.get("output_config").is_none());
    let none_body: Value = serde_json::from_slice(&sent[1].body).unwrap();
    assert_eq!(none_body["output_config"]["effort"], "none");
    let manual_body: Value = serde_json::from_slice(&sent[2].body).unwrap();
    assert!(manual_body.get("output_config").is_none());
}

#[tokio::test]
async fn openai_effort_respects_disabled_thinking_none_off_and_budget() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            json!({"stream": true}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_OK, "text/event-stream"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_reply("ok"))
        .mount(&upstream)
        .await;

    let state = state_from(json!({
        "providers": [{
            "id": "p", "type": "openai", "base_url": upstream.uri(), "api_key": "k",
            "maxEffort": "max", "defaultEffort": "high",
            "models": {"claude-p-00000000": "deepseek-v4.1-flash"}
        }]
    }));
    let ask = |extra: Value| {
        let mut body = json!({
            "model": "claude-p-00000000", "max_tokens": 4000,
            "messages": [{"role": "user", "content": "hi"}]
        });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        post_messages(body)
    };

    for payload in [
        json!({"thinking": {"type": "disabled"}}),
        json!({"stream": true, "thinking": {"type": "disabled"}}),
        json!({"output_config": {"effort": "none"}}),
        json!({"output_config": {"effort": "off"}}),
        json!({"output_config": {"effort": "low"}}),
        json!({"thinking": {"type": "enabled", "budget_tokens": 2000}}),
        json!({}),
    ] {
        let resp = app(state.clone()).oneshot(ask(payload)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = resp.into_body().collect().await.unwrap();
    }

    let sent: Vec<Value> = posts(&upstream)
        .await
        .into_iter()
        .map(|req| serde_json::from_slice(&req.body).unwrap())
        .collect();
    assert_eq!(sent.len(), 7);
    assert!(sent[0].get("reasoning_effort").is_none());
    assert!(sent[1].get("reasoning_effort").is_none());
    assert!(sent[2].get("reasoning_effort").is_none());
    assert!(sent[3].get("reasoning_effort").is_none());
    assert_eq!(sent[4]["reasoning_effort"], "low");
    assert_eq!(sent[5]["reasoning_effort"], "low");
    assert_eq!(sent[6]["reasoning_effort"], "high");
}

#[tokio::test]
async fn session_id_and_user_agent_reach_provider() {
    let upstream = MockServer::start().await;
    let reply = json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                     "finish_reason": "stop"}]
    });
    // Заголовок Claude Code и запасной путь через metadata.user_id дают один и тот же ID.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("x-opencode-session", "conv-1"))
        .and(header(
            "user-agent",
            concat!("provider-gateway-for-claude/", env!("CARGO_PKG_VERSION")),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
        .expect(2)
        .mount(&upstream)
        .await;

    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "go", "type": "openai", "base_url": format!("{}/v1", upstream.uri()), "api_key": "k",
        "models": {"claude-go-00000000": "glm-5"}, "session_header": "X-OpenCode-Session"
    }]}))
    .unwrap();
    let state = AppState::new(
        ModelRouter::new(file).unwrap(),
        "local-token".into(),
        false,
        "user:inference".into(),
    )
    .unwrap();
    let body = json!({"model": "claude-go-00000000", "max_tokens": 32,
                      "messages": [{"role": "user", "content": "hi"}]});
    let mut by_header = post_messages(body.clone());
    by_header
        .headers_mut()
        .insert("x-claude-code-session-id", "conv-1".parse().unwrap());
    let first = app(state.clone()).oneshot(by_header).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);

    let mut with_meta = body;
    with_meta["metadata"] = json!({"user_id": r#"{"device_id":"d","session_id":"conv-1"}"#});
    let second = app(state).oneshot(post_messages(with_meta)).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_model_that_rejects_images_gets_the_request_without_them_and_is_remembered() {
    let upstream = MockServer::start().await;
    // Как `glm-5.3` на OpenCode: любая картинка — 400 «the request is invalid».
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains("image_url"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "[invalid_request] the request is invalid"}
        })))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"seen\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            "text/event-stream",
        ))
        .with_priority(10)
        .mount(&upstream)
        .await;

    let state = state_with(&upstream.uri(), "openai", "glm-5.3");
    // Каждый запрос — с новой картинкой: одну и ту же (из истории) за подтверждение
    // не считаем, см. `the_same_picture_in_the_history_is_not_a_second_confirmation`.
    let ask = |size: u32| {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                             "data": screenshot_png(size, size)}},
                {"type": "text", "text": "what is this"}
            ]}]
        }))
    };
    let first = app(state.clone()).oneshot(ask(64)).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let body = text_body(first).await;
    assert!(body.contains("\"text\":\"seen\""), "{body}");
    let requests = posts(&upstream).await;
    // Отказ на запрос с картинкой и успех без неё.
    assert_eq!(requests.len(), 2);
    let retried = String::from_utf8_lossy(&requests[1].body).to_string();
    assert!(!retried.contains("image_url"));
    assert!(retried.contains("[image omitted"));
    assert!(retried.contains("what is this"));

    // Один случай ещё не приговор: второй запрос снова пробует с картинкой (отказ и успех
    // без неё) и этим подтверждает, что дело в картинках.
    let second = app(state.clone()).oneshot(ask(65)).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    text_body(second).await;
    assert_eq!(posts(&upstream).await.len(), 4);

    // Теперь модель выучена: запрос уходит сразу без картинки, без лишнего отказа.
    let third = app(state).oneshot(ask(66)).await.unwrap();
    assert_eq!(third.status(), StatusCode::OK);
    text_body(third).await;
    assert_eq!(posts(&upstream).await.len(), 5);

    // Другая причина 400 (картинок нет) — ошибка как есть, без повторов.
    let plain = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "bad request"}
        })))
        .mount(&plain)
        .await;
    let response = app(state_with(&plain.uri(), "openai", "gpt-5.2"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(posts(&plain).await.len(), 1);
}

const SSE_OK: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

fn refuse_when_body_has(needle: &str, message: &str) -> Mock {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains(needle))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(json!({"error": {"message": message}})),
        )
        .with_priority(1)
}

fn answer_ok() -> Mock {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_OK, "text/event-stream"))
        .with_priority(10)
}

/// Провайдер с уровнем рассуждения: в запросах есть `reasoning_effort`.
fn effort_state(base_url: &str) -> AppState {
    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "p", "type": "openai", "base_url": base_url, "api_key": "k",
        "max_effort": "high", "default_effort": "high",
        "models": {"claude-p-00000000": "some-model"}
    }]}))
    .unwrap();
    AppState::new(
        ModelRouter::new(file).unwrap(),
        "local-token".into(),
        false,
        "user:inference".into(),
    )
    .unwrap()
}

fn plain_ask() -> Request<Body> {
    post_messages(json!({
        "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    }))
}

#[tokio::test]
async fn an_unexplained_400_climbs_the_ladder_one_step_at_a_time() {
    let upstream = MockServer::start().await;
    // Провайдер не понимает `reasoning_effort` и отвечает общим 400.
    refuse_when_body_has("reasoning_effort", "the request is invalid")
        .mount(&upstream)
        .await;
    answer_ok().mount(&upstream).await;
    let state = effort_state(&upstream.uri());

    for expected_total in [2, 4] {
        let response = app(state.clone()).oneshot(plain_ask()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(text_body(response).await.contains("\"text\":\"ok\""));
        assert_eq!(posts(&upstream).await.len(), expected_total);
    }
    // Выучено: поле убирается заранее.
    let response = app(state).oneshot(plain_ask()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    text_body(response).await;
    let requests = posts(&upstream).await;
    assert_eq!(requests.len(), 5);
    assert!(!String::from_utf8_lossy(&requests[4].body).contains("reasoning_effort"));
}

#[tokio::test]
async fn only_the_step_that_made_the_difference_is_learned() {
    let upstream = MockServer::start().await;
    // Мешает только `reasoning_effort`; картинки провайдер принимает.
    refuse_when_body_has("reasoning_effort", "the request is invalid")
        .mount(&upstream)
        .await;
    answer_ok().mount(&upstream).await;
    let state = effort_state(&upstream.uri());
    let with_image = || {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                             "data": screenshot_png(32, 32)}},
                {"type": "text", "text": "look"}
            ]}]
        }))
    };
    // Лесенка сначала убирает картинки (отказ остаётся), потом уровень рассуждения.
    for expected_total in [3, 6] {
        let response = app(state.clone()).oneshot(with_image()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        text_body(response).await;
        assert_eq!(posts(&upstream).await.len(), expected_total);
    }
    assert_eq!(
        state.profiles.snapshot(),
        vec![(
            "p/some-model".to_string(),
            vec![ctp_gateway::openai::adapt::Step::Effort]
        )]
    );
    // Дальше уходит один запрос: без уровня рассуждения, но с картинкой.
    let response = app(state).oneshot(with_image()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    text_body(response).await;
    let requests = posts(&upstream).await;
    assert_eq!(requests.len(), 7);
    let last = String::from_utf8_lossy(&requests[6].body);
    assert!(last.contains("image_url"));
    assert!(!last.contains("reasoning_effort"));
}

#[tokio::test]
async fn a_422_that_echoes_the_request_still_climbs_the_ladder() {
    let upstream = MockServer::start().await;
    // FastAPI/vLLM повторяют ввод: в нём есть и «context», и «token».
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains("reasoning_effort"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({"detail": [{
            "type": "extra_forbidden", "loc": ["body", "reasoning_effort"],
            "msg": "Extra inputs are not permitted",
            "input": {"messages": [{"content": "the context and the token budget"}]}
        }]})))
        .with_priority(1)
        .mount(&upstream)
        .await;
    answer_ok().mount(&upstream).await;
    let response = app(effort_state(&upstream.uri()))
        .oneshot(plain_ask())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text_body(response).await.contains("\"text\":\"ok\""));
    assert_eq!(posts(&upstream).await.len(), 2);
}

#[tokio::test]
async fn openais_wording_about_a_long_tool_name_reaches_the_name_step_and_restores_it_without_a_stream()
 {
    let long = format!("mcp__server__{}", "w".repeat(70));
    let safe = ctp_gateway::openai::adapt::safe_name(&long);
    let upstream = MockServer::start().await;
    refuse_when_body_has(
        &"w".repeat(65),
        "Invalid 'tools[0].function.name': string too long. Expected a string with maximum length 64",
    )
    .mount(&upstream)
    .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": null,
                "tool_calls": [{"id": "call_1", "type": "function",
                                "function": {"name": safe, "arguments": "{}"}}]}}]
        })))
        .with_priority(10)
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "some-model"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "tools": [{"name": long, "description": "d", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "go"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["content"][0]["type"], "tool_use");
    assert_eq!(body["content"][0]["name"], long.as_str());
    assert_eq!(body["stop_reason"], "tool_use");
}

#[tokio::test]
async fn long_tool_names_are_shortened_for_the_provider_and_restored_for_the_client() {
    let long = format!("mcp__server__{}", "q".repeat(70));
    let safe = ctp_gateway::openai::adapt::safe_name(&long);
    let upstream = MockServer::start().await;
    // Строгий провайдер: имя инструмента длиннее 64 — 400.
    refuse_when_body_has(&"q".repeat(65), "the request is invalid")
        .mount(&upstream)
        .await;
    let call = format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{{\"name\":\"{safe}\",\"arguments\":\"{{}}\"}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(call, "text/event-stream"))
        .with_priority(10)
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "some-model"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "tools": [{"name": long, "description": "d", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "go"}]
        })))
        .await
        .unwrap();
    let body = text_body(response).await;
    let blocks = started_blocks(&body);
    assert_eq!(blocks[0]["type"], "tool_use", "{body}");
    assert_eq!(blocks[0]["name"], long.as_str());
    assert!(!body.contains(&safe));
}

#[tokio::test]
async fn context_overflow_becomes_anthropics_prompt_too_long_without_the_ladder() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
            "message": "This model's maximum context length is 8192 tokens, you sent 9000"
        }})))
        .mount(&upstream)
        .await;
    let response = app(effort_state(&upstream.uri()))
        .oneshot(plain_ask())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("prompt is too long: "),
        "{body}"
    );
    // Это не капризы модели: лесенка не гоняется, запрос один.
    assert_eq!(posts(&upstream).await.len(), 1);
}

#[tokio::test]
async fn desktop_user_agent_does_not_reach_the_provider() {
    // Anthropic answers an API key whose user-agent is interactive Claude Code (the Code tab's
    // claude-desktop-3p, cli, no label) with "credit balance is too low" (ADR-008): it goes as
    // `claude -p` (sdk-cli); SDK labels and other clients stay as they are.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
        .mount(&upstream)
        .await;
    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "p", "type": "anthropic", "base_url": upstream.uri(), "api_key": "sk-upstream",
        "models": {"claude-p-00000000": "m"}
    }]}))
    .unwrap();
    let state = AppState::new(
        ModelRouter::new(file).unwrap(),
        "local-token".into(),
        false,
        "user:inference".into(),
    )
    .unwrap();
    for (sent, expected) in [
        (
            "claude-cli/2.1.330 (external, claude-desktop-3p)",
            "claude-cli/2.1.330 (external, sdk-cli)",
        ),
        (
            "claude-cli/2.1.331 (external, cli)",
            "claude-cli/2.1.331 (external, sdk-cli)",
        ),
        (
            "claude-cli/2.1.330",
            "claude-cli/2.1.330 (external, sdk-cli)",
        ),
        (
            "claude-cli/2.1.330 (external, sdk-ts)",
            "claude-cli/2.1.330 (external, sdk-ts)",
        ),
        ("my-client/1.0", "my-client/1.0"),
    ] {
        let mut request = post_messages(json!({"model": "claude-p-00000000", "max_tokens": 8,
                                               "messages": [{"role": "user", "content": "hi"}]}));
        request
            .headers_mut()
            .insert("user-agent", sent.parse().unwrap());
        let response = app(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let got = posts(&upstream).await;
        assert_eq!(
            got.last().unwrap().headers["user-agent"],
            expected,
            "{sent}"
        );
    }
    // The same label sits in Claude Code's attribution block at the top of `system`.
    let billing = |entrypoint: &str| {
        format!("x-anthropic-billing-header: cc_version=2.1.330.d7d; cc_entrypoint={entrypoint};")
    };
    for (sent, expected) in [
        ("claude-desktop-3p", "sdk-cli"),
        ("cli", "sdk-cli"),
        ("sdk-ts", "sdk-ts"),
    ] {
        let request = post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 8,
            "system": [{"type": "text", "text": billing(sent)}, {"type": "text", "text": "cc_entrypoint=cli"}],
            "messages": [{"role": "user", "content": "hi"}]
        }));
        let response = app(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let got = posts(&upstream).await;
        let body: Value = serde_json::from_slice(&got.last().unwrap().body).unwrap();
        assert_eq!(body["system"][0]["text"], billing(expected), "{sent}");
        // Only the attribution block is touched.
        assert_eq!(body["system"][1]["text"], "cc_entrypoint=cli");
    }
}

#[tokio::test]
async fn provider_headers_replace_claudes_and_the_retry_headers_come_back() {
    // A provider that rejects Claude Code's betas: its config blanks anthropic-beta and pins the
    // version. A non-ASCII value goes through instead of failing every request with 502.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .insert_header("x-should-retry", "false")
                .insert_header("request-id", "req_1")
                .insert_header("anthropic-ratelimit-requests-remaining", "0")
                .set_body_json(json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}})),
        )
        .mount(&upstream)
        .await;
    let file: ProvidersFile = serde_json::from_value(json!({"providers": [{
        "id": "p", "type": "anthropic", "base_url": upstream.uri(), "api_key": "sk-upstream",
        "models": {"claude-p-00000000": "m"},
        "headers": {"anthropic-beta": "", "anthropic-version": "2023-01-01", "X-Title": "Мой шлюз"}
    }]}))
    .unwrap();
    let state = AppState::new(
        ModelRouter::new(file).unwrap(),
        "local-token".into(),
        false,
        "user:inference".into(),
    )
    .unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", "local-token")
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "context-1m-2025-08-07")
        .body(Body::from(
            json!({"model": "claude-p-00000000", "max_tokens": 8,
                   "messages": [{"role": "user", "content": "hi"}]})
            .to_string(),
        ))
        .unwrap();
    let response = app(state).oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 429);
    for (name, value) in [
        ("retry-after", "7"),
        ("x-should-retry", "false"),
        ("request-id", "req_1"),
        ("anthropic-ratelimit-requests-remaining", "0"),
    ] {
        assert_eq!(response.headers()[name], value, "{name}");
    }
    let sent = &posts(&upstream).await[0];
    let versions: Vec<_> = sent.headers.get_all("anthropic-version").iter().collect();
    assert_eq!(versions, ["2023-01-01"]);
    assert!(sent.headers.get("anthropic-beta").is_none());
    // http accepts bytes above ASCII in a value: the title goes as it is, the request is not a 502.
    assert!(sent.headers.get("x-title").is_some());
}

#[tokio::test]
async fn an_anthropic_type_provider_overflow_also_becomes_prompt_too_long() {
    // DeepSeek, GLM, Kimi on their Anthropic endpoints word the overflow their own way.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"type": "error", "error": {
            "type": "invalid_request_error",
            "message": "This model's maximum context length is 131072 tokens. However, you requested 140000 tokens"
        }})))
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "anthropic", "deepseek-chat"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(
        body["error"]["message"], "prompt is too long: 140000 tokens > 131072 maximum",
        "{body}"
    );
}

#[tokio::test]
async fn a_ladder_that_helps_nothing_cools_down_and_forgets_nothing() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "the request is invalid"}
        })))
        .mount(&upstream)
        .await;
    let state = effort_state(&upstream.uri());
    let response = app(state.clone()).oneshot(plain_ask()).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    // Основной запрос и упрощённый без `reasoning_effort`; дальше шагов нет.
    assert_eq!(posts(&upstream).await.len(), 2);
    // Остужение: следующий отказ той же модели — без лесенки.
    let again = app(state.clone()).oneshot(plain_ask()).await.unwrap();
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    assert_eq!(posts(&upstream).await.len(), 3);
    assert!(state.profiles.snapshot().is_empty());
}

#[tokio::test]
async fn provider_errors_keep_their_kind_for_claude_code() {
    // (provider status, status Claude gets, kind): 503 is Anthropic's 529, money is 402.
    // A plain 413 stays request_too_large: Claude Code 2.1.334 compacts only on an overflow
    // wording, which becomes a 400 "prompt is too long" without that word.
    for (status, sent, kind) in [
        (400, 400, "invalid_request_error"),
        (413, 413, "request_too_large"),
        (422, 422, "invalid_request_error"),
        (401, 401, "authentication_error"),
        (402, 402, "billing_error"),
        (403, 403, "permission_error"),
        (404, 404, "not_found_error"),
        (429, 429, "rate_limit_error"),
        (529, 529, "overloaded_error"),
        (503, 529, "overloaded_error"),
        (504, 504, "timeout_error"),
        (500, 500, "api_error"),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": {"message": "nope"}
            })))
            .mount(&upstream)
            .await;
        let response = app(state_with(&upstream.uri(), "openai", "m"))
            .oneshot(plain_ask())
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), sent, "{status}");
        assert_eq!(json_body(response).await["error"]["type"], kind, "{status}");
    }
}

#[tokio::test]
async fn repeated_tool_names_are_sent_once() {
    let upstream = MockServer::start().await;
    answer_ok().mount(&upstream).await;
    let tool = json!({"name": "same", "description": "d", "input_schema": {"type": "object"}});
    let response = app(state_with(&upstream.uri(), "openai", "m"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "tools": [tool.clone(), tool],
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    text_body(response).await;
    let sent: Value = serde_json::from_slice(&posts(&upstream).await[0].body).unwrap();
    assert_eq!(sent["tools"].as_array().unwrap().len(), 1);
}

/// Base64 PNG `width`×`height` весом с настоящий скриншот (~300 КБ).
fn screenshot_png(width: u32, height: u32) -> String {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend(std::iter::repeat_n(0x5a, 300_000));
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for k in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * k) & 63) as usize] as char);
        }
        out.push_str(&"=".repeat(3 - chunk.len()));
    }
    out
}

/// Скриншот так, как его присылает инструмент автоматизации рабочего стола: внутри `tool_result`.
fn messages_with_screenshot() -> Value {
    json!([
        {"role": "user", "content": "look"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "shot", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                         "data": screenshot_png(1920, 1140)}},
            {"type": "text", "text": "screenshot"}
        ]}]}
    ])
}

#[tokio::test]
async fn screenshots_count_by_size_where_claude_code_reads_the_context() {
    // count_tokens (панель «Контекст») у OpenAI-провайдера — локальная оценка.
    let state = state_with("http://127.0.0.1:9", "openai", "gpt-5.2");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/messages/count_tokens")
        .header("x-api-key", "local-token")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"model": "claude-p-00000000", "messages": messages_with_screenshot()})
                .to_string(),
        ))
        .unwrap();
    let counted = json_body(app(state).oneshot(request).await.unwrap()).await;
    let tokens = counted["input_tokens"].as_u64().unwrap();
    // ~1,5 тыс. за картинку, а не ~250 тыс. за её base64.
    assert!((1000..3000).contains(&tokens), "{tokens}");

    // input_tokens в message_start потокового ответа — по ним Claude Code решает о сжатии.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            "text/event-stream",
        ))
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "gpt-5.2"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": messages_with_screenshot()
        })))
        .await
        .unwrap();
    let body = text_body(response).await;
    let start: Value = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|event| event["type"] == "message_start")
        .unwrap();
    let tokens = start["message"]["usage"]["input_tokens"].as_u64().unwrap();
    assert!((1000..3000).contains(&tokens), "{tokens}");
}

fn unreadable_body() -> Body {
    // A body that fails when it is read: a gateway that reads it before it checks the token
    // answers something other than 401 (and with a huge real body it would buffer it first).
    Body::from_stream(futures_util::stream::iter(vec![
        Err::<axum::body::Bytes, _>(std::io::Error::other("body must not be read")),
    ]))
}

#[tokio::test]
async fn an_unauthorized_request_is_refused_before_its_body_is_read() {
    let state = state_with("http://127.0.0.1:9", "openai", "gpt-5.2");
    for uri in ["/v1/messages", "/v1/messages/count_tokens"] {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("x-api-key", "wrong-token")
            .header("content-type", "application/json")
            .body(unreadable_body())
            .unwrap();
        let response = app(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        let body = json_body(response).await;
        assert_eq!(body["error"]["type"], "authentication_error", "{uri}");
    }
}

#[tokio::test]
async fn the_small_routes_do_not_take_big_bodies() {
    // The oauth stubs and /search carry a few bytes; a big body there is refused, not buffered.
    let state = state_with("http://127.0.0.1:9", "openai", "gpt-5.2");
    let big = "x".repeat(70 * 1024);
    for uri in ["/v1/oauth/token", "/v1/oauth/org/authorize", "/search"] {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(big.clone()))
            .unwrap();
        let response = app(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
    }
}

#[tokio::test]
async fn a_broken_provider_stream_ends_with_the_error_not_with_a_normal_stop() {
    // After an `error` event Anthropic's stream is over. A `message_delta` with end_turn and
    // a `message_stop` behind it would pass a cut answer off as a finished one.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"half\"}}]}\n\ndata: {not json\n\n",
            "text/event-stream",
        ))
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "gpt-5.2"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    let body = text_body(response).await;
    assert!(body.contains("upstream sent invalid JSON"), "{body}");
    assert!(body.contains("\"text\":\"half\""), "{body}");
    assert!(!body.contains("message_stop"), "{body}");
    assert!(!body.contains("\"stop_reason\":\"end_turn\""), "{body}");
}

#[tokio::test]
async fn a_stream_closed_without_an_end_is_an_error_not_a_finished_answer() {
    // The provider closed the body cleanly: no finish_reason, no [DONE]. A subagent's report cut
    // here must not reach Claude Code as a complete one. A stream with an end but no [DONE] is fine.
    for (tail, finished) in [
        ("", false),
        (
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            true,
        ),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"half\"}}}}]}}\n\n{tail}"),
                "text/event-stream",
            ))
            .mount(&upstream)
            .await;
        let response = app(state_with(&upstream.uri(), "openai", "gpt-5.2"))
            .oneshot(post_messages(json!({
                "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            })))
            .await
            .unwrap();
        let body = text_body(response).await;
        assert_eq!(body.contains("message_stop"), finished, "{body}");
        assert_eq!(
            body.contains("ended before the answer was finished"),
            !finished,
            "{body}"
        );
    }
}

fn history_with_thinking() -> Value {
    json!([
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "plan A", "signature": ""},
            {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}
        ]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]}
    ])
}

#[tokio::test]
async fn a_provider_that_refuses_reasoning_content_gets_the_request_without_it() {
    // DeepSeek needs the field back, others answer a bare 400: the first rung of the ladder takes
    // the field out and the request goes through.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains(
            "reasoning_content",
        ))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "[invalid_request] the request is invalid"}
        })))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_ok())
        .with_priority(10)
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "gpt-5.2"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "tools": [{"name": "read", "description": "r", "input_schema": {"type": "object"}}],
            "messages": history_with_thinking()
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = posts(&upstream).await;
    assert_eq!(requests.len(), 2);
    assert!(
        String::from_utf8_lossy(&requests[0].body).contains("\"reasoning_content\":\"plan A\"")
    );
    assert!(!String::from_utf8_lossy(&requests[1].body).contains("reasoning_content"));
}

/// Matches a request whose body does NOT contain the text.
struct Lacks(&'static str);

impl wiremock::Match for Lacks {
    fn matches(&self, request: &wiremock::Request) -> bool {
        !String::from_utf8_lossy(&request.body).contains(self.0)
    }
}

#[tokio::test]
async fn a_provider_that_needs_reasoning_content_keeps_it_while_the_ladder_goes_on() {
    // DeepSeek in thinking mode: 400 without the field, and 400 for a picture it cannot take.
    // The first rung (no reasoning) cannot help: it must be undone, or the rungs after it would
    // be tried on a request that is broken for good.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains("image_url"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "[invalid_request] the request is invalid"}
        })))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(Lacks("reasoning_content"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "[invalid_request] the request is invalid"}
        })))
        .with_priority(2)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_ok())
        .with_priority(10)
        .mount(&upstream)
        .await;
    let mut messages = history_with_thinking();
    messages[2]["content"] = json!([
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                     "data": screenshot_png(64, 64)}}
    ]);
    let response = app(state_with(&upstream.uri(), "openai", "deepseek-x"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "tools": [{"name": "read", "description": "r", "input_schema": {"type": "object"}}],
            "messages": messages
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = posts(&upstream).await;
    let last = String::from_utf8_lossy(&requests.last().unwrap().body).to_string();
    assert!(
        last.contains("reasoning_content"),
        "the field must be back: {last}"
    );
    assert!(!last.contains("image_url"));
}

#[tokio::test]
async fn a_provider_that_refuses_the_field_and_a_picture_gets_both_taken_out() {
    // Two obstacles at once: neither rung helps alone. After the others the field goes out too.
    let upstream = MockServer::start().await;
    for needle in ["image_url", "reasoning_content"] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(wiremock::matchers::body_string_contains(needle))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"message": "[invalid_request] the request is invalid"}
            })))
            .with_priority(1)
            .mount(&upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_ok())
        .with_priority(10)
        .mount(&upstream)
        .await;
    let mut messages = history_with_thinking();
    messages[2]["content"] = json!([
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                     "data": screenshot_png(64, 64)}}
    ]);
    let response = app(state_with(&upstream.uri(), "openai", "strict-x"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "tools": [{"name": "read", "description": "r", "input_schema": {"type": "object"}}],
            "messages": messages
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = posts(&upstream).await;
    let last = String::from_utf8_lossy(&requests.last().unwrap().body).to_string();
    assert!(
        !last.contains("image_url") && !last.contains("reasoning_content"),
        "{last}"
    );
}

#[tokio::test]
async fn when_only_the_reasoning_field_was_tried_and_nothing_helps_the_model_cools_down() {
    // The request is broken for another reason: the field comes out once (and goes back), the
    // client gets the first refusal, and the next request is not walked down the ladder again.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "[invalid_request] the request is invalid"}
        })))
        .mount(&upstream)
        .await;
    let state = state_with(&upstream.uri(), "openai", "broken-x");
    let ask = || {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "tools": [{"name": "read", "description": "r", "input_schema": {"type": "object"}}],
            "messages": history_with_thinking()
        }))
    };
    let first = app(state.clone()).oneshot(ask()).await.unwrap();
    assert_eq!(first.status(), StatusCode::BAD_REQUEST);
    // The original request and one without the field.
    assert_eq!(posts(&upstream).await.len(), 2);
    let second = app(state.clone()).oneshot(ask()).await.unwrap();
    assert_eq!(second.status(), StatusCode::BAD_REQUEST);
    // Cooled down: one request, no ladder.
    assert_eq!(posts(&upstream).await.len(), 3);
}

/// The history after Claude Code's "strip": the old thinking is taken out.
fn history_without_thinking() -> Value {
    let mut messages = history_with_thinking();
    let removed = messages[1]["content"].as_array_mut().unwrap().remove(0);
    assert_eq!(removed["type"], "thinking");
    messages
}

/// The same history with thinking Anthropic encrypted; the OpenAI path drops such a block.
fn history_with_redacted_thinking() -> Value {
    let mut messages = history_with_thinking();
    messages[1]["content"][0] = json!({"type": "redacted_thinking", "data": "opaque"});
    messages
}

/// A request of Claude Code with tools and the given history.
fn ask_with_history(messages: Value) -> Request<Body> {
    post_messages(json!({
        "model": "claude-p-00000000", "max_tokens": 32,
        "tools": [{"name": "read", "description": "r", "input_schema": {"type": "object"}}],
        "messages": messages
    }))
}

#[tokio::test]
async fn claude_codes_replayed_thinking_probe_costs_the_openai_path_one_call_per_retry() {
    // Claude Code 2.1.334 answers a 400 on a history with thinking by sending the same request
    // again, then one without the old thinking. With plain thinking the first refusal already
    // tried the request without the field and cooled the model down; redacted thinking never
    // reaches the provider, so there is nothing to try. Either way the probe adds one call per
    // turn, and every answer stays Anthropic's invalid_request_error.
    for (history, calls) in [
        (history_with_thinking(), [2, 3, 4]),
        (history_with_redacted_thinking(), [1, 2, 3]),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"message": "[invalid_request] the request is invalid"}
            })))
            .mount(&upstream)
            .await;
        let state = state_with(&upstream.uri(), "openai", "broken-x");
        let block = history[1]["content"][0]["type"].clone();
        for ((turn, messages), calls) in [
            ("main", history.clone()),
            ("repeat", history.clone()),
            ("strip", history_without_thinking()),
        ]
        .into_iter()
        .zip(calls)
        {
            let response = app(state.clone())
                .oneshot(ask_with_history(messages))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{block} {turn}");
            let body = json_body(response).await;
            assert_eq!(body["type"], "error", "{block} {turn}");
            assert_eq!(
                body["error"]["type"], "invalid_request_error",
                "{block} {turn}"
            );
            assert_eq!(posts(&upstream).await.len(), calls, "{block} {turn}");
        }
    }
}

#[tokio::test]
async fn claude_codes_replayed_thinking_probe_reaches_an_anthropic_type_provider_as_is() {
    // A provider that refuses thinking it did not sign. Each refusal goes back untouched, so
    // Claude Code's probe drops the old thinking and gets its answer: three calls, none added.
    let upstream = MockServer::start().await;
    // `request_id` is the provider's own: a refusal rebuilt by the gateway would not have it.
    let refusal = json!({"type": "error", "error": {
        "type": "invalid_request_error",
        "message": "messages.1.content.0: invalid signature in thinking block"
    }, "request_id": "req_provider_1"});
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(wiremock::matchers::body_string_contains(
            "\"type\":\"thinking\"",
        ))
        .respond_with(ResponseTemplate::new(400).set_body_json(refusal.clone()))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(anthropic_reply("ok"))
        .with_priority(10)
        .mount(&upstream)
        .await;
    let state = state_with(&upstream.uri(), "anthropic", "glm-x");
    for (turn, messages, status, calls) in [
        ("main", history_with_thinking(), 400, 1),
        ("repeat", history_with_thinking(), 400, 2),
        ("strip", history_without_thinking(), 200, 3),
    ] {
        let response = app(state.clone())
            .oneshot(ask_with_history(messages))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status, "{turn}");
        if status == 400 {
            // The bytes wiremock sent: `set_body_json` writes compact JSON, as `to_string` does.
            assert_eq!(text_body(response).await, refusal.to_string(), "{turn}");
        }
        assert_eq!(posts(&upstream).await.len(), calls, "{turn}");
    }
}

fn chat_ok() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
    }))
}

#[tokio::test]
async fn a_screenshot_in_a_tool_result_reaches_the_model_as_a_picture() {
    // OpenAI tool messages carry text only: the picture follows in a user message, right after
    // the tool messages. It used to become the word "[image]", so the model never saw the screen.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_ok())
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "gpt-5.2"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "messages": messages_with_screenshot()
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent: Value = posts(&upstream).await[0].body_json().unwrap();
    let messages = sent["messages"].as_array().unwrap();
    let tool = messages.iter().position(|m| m["role"] == "tool").unwrap();
    let text = messages[tool]["content"].as_str().unwrap();
    assert!(
        text.contains("screenshot") && text.contains("attached below"),
        "{text}"
    );
    let picture = &messages[tool + 1];
    assert_eq!(picture["role"], "user");
    let parts = picture["content"].as_array().unwrap();
    let image = parts.iter().find(|p| p["type"] == "image_url").unwrap();
    assert!(
        image["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
}

#[tokio::test]
async fn a_screenshot_from_a_tool_is_dropped_for_a_model_that_rejects_images() {
    // The picture now travels like any other: a model without vision answers 400, and the
    // ladder retries without it, keeping the text of the tool result.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains("image_url"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "[invalid_request] the request is invalid"}
        })))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_ok())
        .with_priority(10)
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "glm-5.3"))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32,
            "messages": messages_with_screenshot()
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = posts(&upstream).await;
    assert_eq!(requests.len(), 2);
    let retried = String::from_utf8_lossy(&requests[1].body).to_string();
    assert!(!retried.contains("image_url"));
    assert!(retried.contains("screenshot"));
}

/// Блоки ответа Claude Code по порядку: (тип, содержимое) из `content_block_start`.
fn started_blocks(sse: &str) -> Vec<Value> {
    sse.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter(|event| event["type"] == "content_block_start")
        .map(|event| event["content_block"].clone())
        .collect()
}

/// Запрос с советником: его объявление (остался `advisorModel` в настройках Claude Code) и
/// блоки старой сессии в истории до провайдера не доходят — ни до какого.
fn ask_with_advisor_history(only_advisor: bool) -> Value {
    let mut tools =
        vec![json!({"type": "advisor_20260301", "name": "advisor", "model": "claude-fable-5-2"})];
    if !only_advisor {
        tools.push(json!({"name": "Read", "input_schema": {"type": "object"}}));
    }
    json!({
        "model": "claude-p-00000000",
        "max_tokens": 32,
        "tools": tools,
        "tool_choice": {"type": "auto"},
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "text", "text": "asking"},
                {"type": "server_tool_use", "id": "srvtoolu_1", "name": "advisor", "input": {}},
                {"type": "advisor_tool_result", "tool_use_id": "srvtoolu_1",
                 "content": {"type": "advisor_result", "text": "advice"}},
                {"type": "text", "text": "then"}
            ]},
            {"role": "user", "content": "go on"}
        ]
    })
}

#[tokio::test]
async fn anthropic_provider_gets_no_advisor_tool_or_blocks() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_x", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
            "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
        .mount(&upstream)
        .await;
    let response = app(state_with(
        &upstream.uri(),
        "anthropic",
        "claude-sonnet-4-5",
    ))
    .oneshot(post_messages(ask_with_advisor_history(false)))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent: Value = serde_json::from_slice(&posts(&upstream).await[0].body).unwrap();
    assert_eq!(sent["tools"].as_array().unwrap().len(), 1);
    assert_eq!(sent["tools"][0]["name"], "Read");
    assert_eq!(
        sent["messages"][1]["content"],
        json!([{"type": "text", "text": "asking"}, {"type": "text", "text": "then"}])
    );
}

#[tokio::test]
async fn openai_provider_gets_no_advisor_function_or_calls() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        })))
        .mount(&upstream)
        .await;
    let state = state_with(&upstream.uri(), "openai", "gpt-5.2");
    for only_advisor in [false, true] {
        let response = app(state.clone())
            .oneshot(post_messages(ask_with_advisor_history(only_advisor)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let requests = posts(&upstream).await;
    let with_read: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let names: Vec<&str> = with_read["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert_eq!(names, ["Read"]);
    let history = with_read["messages"].to_string();
    assert!(
        !history.contains("advisor") && !history.contains("srvtoolu"),
        "{history}"
    );
    let reply: Vec<&Value> = with_read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(reply.len(), 1);
    assert!(reply[0]["content"].as_str().unwrap().contains("asking"));
    assert!(reply[0]["content"].as_str().unwrap().contains("then"));
    // Был только советник: ни пустого `tools`, ни выбора инструмента без инструментов.
    let bare: Value = serde_json::from_slice(&requests[1].body).unwrap();
    for key in ["tools", "tool_choice", "parallel_tool_calls"] {
        assert!(bare.get(key).is_none(), "{key}: {bare}");
    }
}

#[tokio::test]
async fn the_same_picture_in_the_history_is_not_a_second_confirmation() {
    let upstream = MockServer::start().await;
    // Битая картинка: провайдер отказывает на ней в любом ходе, где она есть в истории.
    refuse_when_body_has("image_url", "You uploaded an unsupported image")
        .mount(&upstream)
        .await;
    answer_ok().mount(&upstream).await;
    let state = state_with(&upstream.uri(), "openai", "gpt-x");
    let turn = |text: &str| {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                                 "data": screenshot_png(40, 40)}},
                    {"type": "text", "text": "look"}]},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": text}
            ]
        }))
    };
    for text in ["one", "two", "three"] {
        let response = app(state.clone()).oneshot(turn(text)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        text_body(response).await;
    }
    assert!(state.profiles.snapshot().is_empty());
}

#[tokio::test]
async fn an_echoing_422_does_not_cut_max_tokens_to_a_number_from_the_echo() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains("reasoning_effort"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({"detail": [{
            "type": "extra_forbidden", "loc": ["body", "reasoning_effort"],
            "msg": "Extra inputs are not permitted",
            "input": {"max_tokens": 32000, "note": "line 120 of the context"}
        }]})))
        .with_priority(1)
        .mount(&upstream)
        .await;
    answer_ok().mount(&upstream).await;
    let response = app(effort_state(&upstream.uri()))
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32000, "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    text_body(response).await;
    let requests = posts(&upstream).await;
    assert_eq!(requests.len(), 2);
    let retried: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(retried.get("reasoning_effort").is_none());
    let sent = retried
        .get("max_tokens")
        .or_else(|| retried.get("max_completion_tokens"))
        .and_then(Value::as_u64);
    assert_eq!(sent, Some(32000));
}

#[tokio::test]
async fn an_overflow_error_inside_the_stream_reaches_claude_code_as_prompt_too_long() {
    let upstream = MockServer::start().await;
    let sse = r#"data: {"error":{"message":"This model's maximum context length is 8192 tokens. However, your messages resulted in 9000 tokens."}}

"#;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&upstream)
        .await;
    let response = app(state_with(&upstream.uri(), "openai", "m"))
        .oneshot(plain_ask())
        .await
        .unwrap();
    let body = text_body(response).await;
    assert!(body.contains("invalid_request_error"), "{body}");
    assert!(
        body.contains("prompt is too long: 9000 tokens > 8192 maximum"),
        "{body}"
    );
}

// ADR-023: the gateway retries the same request on the backup model, once, before the client
// gets a byte of the answer.

fn state_from(config: Value) -> AppState {
    let file: ProvidersFile = serde_json::from_value(config).unwrap();
    let router = ModelRouter::new(file).unwrap();
    AppState::new(router, "local-token".into(), false, "user:inference".into()).unwrap()
}

fn pair_state(
    primary_url: &str,
    primary_kind: &str,
    backup_url: &str,
    backup_kind: &str,
) -> AppState {
    state_from(json!({
        "default": "claude-p-00000000",
        "backup": "claude-b-11111111",
        "providers": [
            {
                "id": "p", "name": "P", "type": primary_kind, "base_url": primary_url,
                "api_key": "sk-primary-key", // agent-kit: allow-secret
                "models": {
                    "claude-p-00000000": "primary-model",
                    "claude-critic-22222222": "critic-model"
                }
            },
            {
                "id": "b", "name": "B", "type": backup_kind, "base_url": backup_url,
                "api_key": "sk-backup-key", // agent-kit: allow-secret
                "models": {"claude-b-11111111": "backup-model"}
            }
        ]
    }))
}

fn ask(model: &str) -> Request<Body> {
    post_messages(json!({
        "model": model,
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "hi"}]
    }))
}

fn chat_reply(text: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "chatcmpl-backup",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3}
    }))
}

fn anthropic_reply(text: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "msg_backup",
        "type": "message",
        "role": "assistant",
        "model": "backup-model",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 5, "output_tokens": 3}
    }))
}

async fn mount_failure(server: &MockServer, kind: &str, status: u16, body: Value) {
    let route = if kind == "anthropic" {
        "/v1/messages"
    } else {
        "/v1/chat/completions"
    };
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

/// Порт, на котором заведомо никто не слушает.
fn closed_port_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

#[tokio::test]
async fn the_backup_model_answers_when_the_main_one_gives_no_usable_answer() {
    for status in [402u16, 429, 500, 502, 503, 504, 529] {
        let primary = MockServer::start().await;
        let backup = MockServer::start().await;
        mount_failure(
            &primary,
            "openai",
            status,
            json!({"error": {"message": "down"}}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer sk-backup-key"))
            .respond_with(chat_reply("backup says hi"))
            .mount(&backup)
            .await;

        let response = app(pair_state(
            &primary.uri(),
            "openai",
            &backup.uri(),
            "openai",
        ))
        .oneshot(ask("claude-p-00000000"))
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK, "status {status}");
        let body = json_body(response).await;
        assert_eq!(
            body["content"][0]["text"], "backup says hi",
            "status {status}"
        );
        // The client asked for its own model and must see it, not the backup's.
        assert_eq!(body["model"], "claude-p-00000000", "status {status}");
        assert_eq!(posts(&backup).await.len(), 1, "status {status}");
    }
}

#[tokio::test]
async fn a_quota_429_and_a_closed_port_also_go_to_the_backup() {
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        429,
        json!({"error": {"message": "You exceeded your current quota"}}),
    )
    .await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("quota backup"))
        .mount(&backup)
        .await;
    let response = app(pair_state(
        &primary.uri(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(ask("claude-p-00000000"))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await["content"][0]["text"],
        "quota backup"
    );

    let backup = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("network backup"))
        .mount(&backup)
        .await;
    let response = app(pair_state(
        &closed_port_url(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(ask("claude-p-00000000"))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await["content"][0]["text"],
        "network backup"
    );
}

#[tokio::test]
async fn request_errors_do_not_move_to_the_backup() {
    for status in [400u16, 401, 403, 404, 413, 422] {
        let primary = MockServer::start().await;
        let backup = MockServer::start().await;
        mount_failure(
            &primary,
            "anthropic",
            status,
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad request"}}),
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(chat_reply("must not happen"))
            .mount(&backup)
            .await;

        let response = app(pair_state(
            &primary.uri(),
            "anthropic",
            &backup.uri(),
            "openai",
        ))
        .oneshot(ask("claude-p-00000000"))
        .await
        .unwrap();

        assert_eq!(response.status().as_u16(), status, "status {status}");
        assert_eq!(posts(&backup).await.len(), 0, "status {status}");
    }
}

#[tokio::test]
async fn a_lasting_400_on_the_openai_path_does_not_move_to_the_backup() {
    // The ladder and Claude Code's probe of a refused turn stay with the main model: a request
    // error is not the provider being down (ADR-023).
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        400,
        json!({"error": {"message": "[invalid_request] the request is invalid"}}),
    )
    .await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("must not happen"))
        .mount(&backup)
        .await;
    let state = pair_state(&primary.uri(), "openai", &backup.uri(), "openai");
    for (turn, messages, calls) in [
        ("main", history_with_thinking(), 2),
        ("repeat", history_with_thinking(), 3),
        ("strip", history_without_thinking(), 4),
    ] {
        let response = app(state.clone())
            .oneshot(ask_with_history(messages))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{turn}");
        assert_eq!(
            json_body(response).await["error"]["type"],
            "invalid_request_error",
            "{turn}"
        );
        assert_eq!(posts(&primary).await.len(), calls, "{turn}");
    }
    assert_eq!(posts(&backup).await.len(), 0);
}

#[tokio::test]
async fn without_a_backup_a_refusal_stays_a_refusal() {
    let primary = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        503,
        json!({"error": {"message": "busy"}}),
    )
    .await;
    let response = app(state_with(&primary.uri(), "openai", "gpt-5.2"))
        .oneshot(ask("claude-p-00000000"))
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 529);
    assert_eq!(posts(&primary).await.len(), 1);
}

#[derive(Clone, Default)]
struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn both_failing_models_leave_the_main_error_and_no_keys_anywhere() {
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .set_body_json(json!({"error": {"message": "slow sk-primary-key"}})),
        )
        .mount(&primary)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"error": {"message": "broke sk-backup-key"}})),
        )
        .mount(&backup)
        .await;

    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(logs.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let response = app(pair_state(
        &primary.uri(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(ask("claude-p-00000000"))
    .await
    .unwrap();
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .map(|value| value.to_str().unwrap().to_string());
    let body = json_body(response).await;
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    drop(guard);

    // The main model's refusal, whole: status, kind, retry-after.
    assert_eq!(status.as_u16(), 429);
    assert_eq!(retry_after.as_deref(), Some("7"));
    assert_eq!(body["error"]["type"], "rate_limit_error");
    let text = body.to_string();
    assert!(!text.contains("sk-primary-key"), "{text}");
    assert!(!text.contains("sk-backup-key"), "{text}");
    assert_eq!(posts(&backup).await.len(), 1);
    assert!(logged.contains("trying the backup"), "{logged}");
    assert!(logged.contains("both the model and the backup"), "{logged}");
    assert!(!logged.contains("sk-primary-key"), "{logged}");
    assert!(!logged.contains("sk-backup-key"), "{logged}");
}

#[tokio::test]
async fn a_stream_from_the_backup_reaches_the_client() {
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        503,
        json!({"error": {"message": "busy"}}),
    )
    .await;
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"backup stream\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&backup)
        .await;

    let response = app(pair_state(
        &primary.uri(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(post_messages(json!({
        "model": "claude-p-00000000",
        "max_tokens": 32,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    })))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = text_body(response).await;
    assert!(body.contains("event: message_start"), "{body}");
    assert!(body.contains("backup stream"), "{body}");
    assert!(body.contains("event: message_stop"), "{body}");
}

#[tokio::test]
async fn a_stream_that_already_started_is_not_moved_to_the_backup() {
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he\"},\"finish_reason\":null}]}\n\n";
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&primary)
        .await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("must not happen"))
        .mount(&backup)
        .await;

    let response = app(pair_state(
        &primary.uri(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(post_messages(json!({
        "model": "claude-p-00000000",
        "max_tokens": 32,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    })))
    .await
    .unwrap();
    let body = text_body(response).await;
    assert!(body.contains("\"type\":\"error\""), "{body}");
    assert_eq!(posts(&backup).await.len(), 0);
}

#[tokio::test]
async fn the_backup_is_not_called_when_it_is_the_same_route() {
    let primary = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        503,
        json!({"error": {"message": "busy"}}),
    )
    .await;
    let state = state_from(json!({
        "default": "claude-p-00000000",
        "backup": "claude-p-00000000",
        "providers": [{
            "id": "p", "type": "openai", "base_url": primary.uri(),
            "models": {"claude-p-00000000": "m"}
        }]
    }));
    let response = app(state).oneshot(ask("claude-p-00000000")).await.unwrap();
    assert_eq!(response.status().as_u16(), 529);
    assert_eq!(posts(&primary).await.len(), 1);
}

#[tokio::test]
async fn a_critic_request_falls_back_and_a_request_for_the_backup_does_not() {
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        503,
        json!({"error": {"message": "busy"}}),
    )
    .await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("critic backup"))
        .mount(&backup)
        .await;

    // The critic is just another route: when it fails, the backup answers.
    let response = app(pair_state(
        &primary.uri(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(ask("claude-critic-22222222"))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["content"][0]["text"], "critic backup");
    assert_eq!(body["model"], "claude-critic-22222222");
    assert_eq!(posts(&backup).await.len(), 1);

    // A request that already goes to the backup is not retried anywhere.
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("must not happen"))
        .mount(&primary)
        .await;
    mount_failure(
        &backup,
        "openai",
        503,
        json!({"error": {"message": "busy"}}),
    )
    .await;
    let response = app(pair_state(
        &primary.uri(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(ask("claude-b-11111111"))
    .await
    .unwrap();
    assert_eq!(response.status().as_u16(), 529);
    assert_eq!(posts(&primary).await.len(), 0);
    assert_eq!(posts(&backup).await.len(), 1);
}

#[tokio::test]
async fn the_backup_gets_the_request_in_its_own_shape_and_effort_ceiling() {
    // OpenAI main model, Anthropic backup: its protocol, its model id, its effort ceiling.
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        500,
        json!({"error": {"message": "down"}}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(anthropic_reply("from anthropic backup"))
        .mount(&backup)
        .await;
    let state = state_from(json!({
        "default": "claude-p-00000000",
        "backup": "claude-b-11111111",
        "providers": [
            {
                "id": "p", "type": "openai", "base_url": primary.uri(),
                "api_key": "sk-primary-key", // agent-kit: allow-secret
                "models": {"claude-p-00000000": "primary-model"}
            },
            {
                "id": "b", "type": "anthropic", "base_url": backup.uri(),
                "api_key": "sk-backup-key", "maxEffort": "high", // agent-kit: allow-secret
                "models": {"claude-b-11111111": "backup-model"}
            }
        ]
    }));
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "output_config": {"effort": "max"},
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await["content"][0]["text"],
        "from anthropic backup"
    );
    let sent: Value = serde_json::from_slice(&posts(&backup).await[0].body).unwrap();
    assert_eq!(sent["model"], "backup-model");
    assert_eq!(sent["output_config"]["effort"], "high");
    assert!(sent.get("reasoning_effort").is_none());

    // Anthropic main model, OpenAI backup: reasoning_effort is built by its own ceiling.
    let primary = MockServer::start().await;
    let backup = MockServer::start().await;
    mount_failure(
        &primary,
        "anthropic",
        500,
        json!({"type": "error", "error": {"message": "down"}}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_reply("from openai backup"))
        .mount(&backup)
        .await;
    let state = state_from(json!({
        "default": "claude-p-00000000",
        "backup": "claude-b-11111111",
        "providers": [
            {
                "id": "p", "type": "anthropic", "base_url": primary.uri(),
                "api_key": "sk-primary-key", // agent-kit: allow-secret
                "models": {"claude-p-00000000": "primary-model"}
            },
            {
                "id": "b", "type": "openai", "base_url": backup.uri(),
                "api_key": "sk-backup-key", "maxEffort": "low", // agent-kit: allow-secret
                "models": {"claude-b-11111111": "backup-model"}
            }
        ]
    }));
    let response = app(state)
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 32,
            "output_config": {"effort": "high"},
            "messages": [{"role": "user", "content": "hi"}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await["content"][0]["text"],
        "from openai backup"
    );
    let sent: Value = serde_json::from_slice(&posts(&backup).await[0].body).unwrap();
    assert_eq!(sent["model"], "backup-model");
    assert_eq!(sent["reasoning_effort"], "low");
    assert!(sent.get("output_config").is_none());
}

#[tokio::test]
async fn local_routes_never_use_the_backup() {
    let backup = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("must not happen"))
        .mount(&backup)
        .await;
    let state = pair_state(&closed_port_url(), "openai", &backup.uri(), "openai");

    // A probe answers locally.
    let response = app(state.clone())
        .oneshot(post_messages(json!({
            "model": "claude-p-00000000",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "."}]
        })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Token counting of an OpenAI provider is local.
    let response = app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages/count_tokens")
                .header("x-api-key", "local-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-p-00000000",
                        "messages": [{"role": "user", "content": "x"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The model list comes from the router.
    let response = app(state)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/models")
                .header("x-api-key", "local-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(posts(&backup).await.len(), 0);
}

#[tokio::test]
async fn an_error_inside_a_200_answer_keeps_the_providers_status() {
    // OpenRouter answers 200 with `{"error": {"code": 429, …}}` when the model's provider refused.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains("\"stream\":true"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"error\":{\"code\":402,\"message\":\"Insufficient credits\"}}\n\n",
            "text/event-stream",
        ))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"error": {"code": 429, "message": "Rate limit exceeded upstream"}}),
        ))
        .with_priority(10)
        .mount(&upstream)
        .await;
    let state = state_with(&upstream.uri(), "openai", "m");
    let ask = |stream: bool| {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": stream,
            "messages": [{"role": "user", "content": "hi"}]
        }))
    };
    let response = app(state.clone()).oneshot(ask(false)).await.unwrap();
    assert_eq!(response.status().as_u16(), 429);
    assert_eq!(
        json_body(response).await["error"]["type"],
        "rate_limit_error"
    );
    let body = text_body(app(state).oneshot(ask(true)).await.unwrap()).await;
    assert!(body.contains("billing_error"), "{body}");
}

#[tokio::test]
async fn a_413_with_pictures_is_retried_without_them_and_nothing_else() {
    // OpenCode answers 413 to a big body with pictures: only the picture step may help.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_string_contains("image_url"))
        .respond_with(
            ResponseTemplate::new(413)
                .set_body_json(json!({"error": {"message": "Request Entity Too Large"}})),
        )
        .with_priority(1)
        .mount(&upstream)
        .await;
    answer_ok().mount(&upstream).await;
    let state = effort_state(&upstream.uri());
    let ask = |size: u32| {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                             "data": screenshot_png(size, size)}},
                {"type": "text", "text": "what is this"}
            ]}]
        }))
    };
    let response = app(state.clone()).oneshot(ask(64)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    text_body(response).await;
    let sent = posts(&upstream).await;
    assert_eq!(sent.len(), 2);
    let retried = String::from_utf8_lossy(&sent[1].body).to_string();
    assert!(!retried.contains("image_url"), "{retried}");
    // The other steps of the ladder did not go along: the level is still there.
    assert!(retried.contains("reasoning_effort"), "{retried}");

    // A 413 is about the size of the body, not the model: retries like this teach nothing,
    // and the next picture still goes to the model.
    for size in [65, 66] {
        let response = app(state.clone()).oneshot(ask(size)).await.unwrap();
        text_body(response).await;
    }
    let sent = posts(&upstream).await;
    assert_eq!(sent.len(), 6);
    assert!(String::from_utf8_lossy(&sent[4].body).contains("image_url"));

    // Without pictures a 413 stays a 413, with no retries.
    let plain = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(413).set_body_json(json!({"error": {"message": "too large"}})),
        )
        .mount(&plain)
        .await;
    let response = app(effort_state(&plain.uri()))
        .oneshot(plain_ask())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
    assert_eq!(posts(&plain).await.len(), 1);
}

async fn api_ps_calls(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/api/ps")
        .count()
}

#[tokio::test]
async fn a_request_longer_than_the_ollama_window_is_not_sent() {
    // Ollama would cut the start of the conversation and answer 200 (ADR-030).
    let ollama = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            {"name": "qwen3:0.6b", "model": "qwen3:0.6b", "context_length": 4096}
        ]})))
        .mount(&ollama)
        .await;
    answer_ok().mount(&ollama).await;
    let state = state_with(&format!("{}/v1", ollama.uri()), "openai", "qwen3:0.6b");
    let ask = |text: String| {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": text}]
        }))
    };
    let response = app(state.clone())
        .oneshot(ask("word ".repeat(20_000)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    let message = body["error"]["message"].as_str().unwrap();
    let tokens = message
        .strip_prefix("prompt is too long: ")
        .and_then(|rest| rest.strip_suffix(" tokens > 4096 maximum"));
    assert!(
        tokens.is_some_and(|n| n.parse::<u64>().is_ok()),
        "{message}"
    );
    assert!(posts(&ollama).await.is_empty());

    // A short one goes, and the window is not asked for again (the refusal asked twice: the
    // second time to see whether the window grew).
    let response = app(state).oneshot(ask("hi".into())).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    text_body(response).await;
    assert_eq!(posts(&ollama).await.len(), 1);
    assert_eq!(api_ps_calls(&ollama).await, 2);

    // Not Ollama (no `/api/ps`): requests go as before, asked once, not every time.
    let other = MockServer::start().await;
    answer_ok().mount(&other).await;
    let state = state_with(&other.uri(), "openai", "local-model");
    for _ in 0..2 {
        let response = app(state.clone())
            .oneshot(ask("word ".repeat(20_000)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        text_body(response).await;
    }
    assert_eq!(posts(&other).await.len(), 2);
    assert_eq!(api_ps_calls(&other).await, 1);
}

async fn mount_api_ps(server: &MockServer, models: Value) {
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": models })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn the_ollama_window_outlives_an_unload_and_is_rechecked_before_a_refusal() {
    let ollama = MockServer::start().await;
    let loaded = json!([{"name": "qwen3:0.6b", "context_length": 4096}]);
    mount_api_ps(&ollama, loaded).await;
    answer_ok().mount(&ollama).await;
    let state = state_with(&format!("{}/v1", ollama.uri()), "openai", "qwen3:0.6b");
    let ask = |text: String| {
        post_messages(json!({
            "model": "claude-p-00000000", "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": text}]
        }))
    };
    let response = app(state.clone()).oneshot(ask("hi".into())).await.unwrap();
    text_body(response).await;

    // After 5 idle minutes Ollama unloads the model: `/api/ps` is empty, the window is the same.
    ollama.reset().await;
    mount_api_ps(&ollama, json!([])).await;
    answer_ok().mount(&ollama).await;
    let response = app(state.clone())
        .oneshot(ask("word ".repeat(20_000)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(posts(&ollama).await.is_empty());

    // Ollama is busy and answers `/api/ps` with an error: the remembered window still holds,
    // on this request and on the next one.
    ollama.reset().await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&ollama)
        .await;
    answer_ok().mount(&ollama).await;
    for _ in 0..2 {
        let response = app(state.clone())
            .oneshot(ask("word ".repeat(20_000)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(posts(&ollama).await.is_empty());

    // The person raised the window and restarted Ollama: the refusal looks again and lets it go.
    ollama.reset().await;
    mount_api_ps(
        &ollama,
        json!([{"name": "qwen3:0.6b", "context_length": 32768}]),
    )
    .await;
    answer_ok().mount(&ollama).await;
    let response = app(state)
        .oneshot(ask("word ".repeat(20_000)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    text_body(response).await;
    assert_eq!(posts(&ollama).await.len(), 1);
}

#[tokio::test]
async fn a_backup_ollama_too_small_for_the_request_returns_the_main_models_failure() {
    // ADR-023: the backup's refusal must not turn a passing overload into a compaction.
    let primary = MockServer::start().await;
    mount_failure(
        &primary,
        "openai",
        529,
        json!({"error": {"message": "overloaded"}}),
    )
    .await;
    let backup = MockServer::start().await;
    mount_api_ps(
        &backup,
        json!([{"name": "backup-model", "context_length": 4096}]),
    )
    .await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("must not happen"))
        .mount(&backup)
        .await;
    let response = app(pair_state(
        &primary.uri(),
        "openai",
        &backup.uri(),
        "openai",
    ))
    .oneshot(post_messages(json!({
        "model": "claude-p-00000000", "max_tokens": 32,
        "messages": [{"role": "user", "content": "word ".repeat(20_000)}]
    })))
    .await
    .unwrap();
    assert_eq!(response.status().as_u16(), 529);
    assert_eq!(
        json_body(response).await["error"]["type"],
        "overloaded_error"
    );
    assert!(posts(&backup).await.is_empty());
}

#[tokio::test]
async fn openrouter_and_opencode_defaults_reach_the_provider() {
    // ADR-030. The host in `base_url` picks the defaults; `chat_completions_url` sends the
    // request to the stub.
    let upstream = MockServer::start().await;
    answer_ok().mount(&upstream).await;
    let chat = format!("{}/v1/chat/completions", upstream.uri());
    let state = state_from(json!({"providers": [
        {"id": "or", "type": "openai", "base_url": "https://openrouter.ai/api/v1",
         "chat_completions_url": chat, "api_key": "k",
         "models": {"claude-or-00000001": "qwen/qwen4-35b-a3b"}},
        {"id": "oc", "type": "openai", "base_url": "https://opencode.ai/zen/v1",
         "chat_completions_url": chat, "api_key": "k",
         "models": {"claude-oc-00000001": "glm-5"}}
    ]}));
    for model in ["claude-or-00000001", "claude-oc-00000001"] {
        let mut request = post_messages(json!({
            "model": model, "max_tokens": 32, "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }));
        request
            .headers_mut()
            .insert("x-claude-code-session-id", "s-1".parse().unwrap());
        let response = app(state.clone()).oneshot(request).await.unwrap();
        text_body(response).await;
    }
    let sent = posts(&upstream).await;
    let (router, zen) = (&sent[0], &sent[1]);
    assert_eq!(
        router.headers["http-referer"],
        "https://github.com/d-ridelman/provider-gateway-for-claude"
    );
    assert_eq!(
        router.headers["x-openrouter-title"],
        "Provider Gateway for Claude"
    );
    assert_eq!(router.headers["x-session-id"], "s-1");
    let body: Value = serde_json::from_slice(&router.body).unwrap();
    assert!(body.get("stream_options").is_none(), "{body}");
    assert_eq!(zen.headers["x-opencode-session"], "s-1");
    assert!(zen.headers.get("http-referer").is_none());
    let body: Value = serde_json::from_slice(&zen.body).unwrap();
    assert_eq!(body["stream_options"]["include_usage"], true);
}

#[tokio::test]
async fn opencode_quota_and_ollama_signin_answers_get_anthropics_words() {
    // An ended OpenCode subscription: the payment card, not retries.
    let opencode = MockServer::start().await;
    mount_failure(
        &opencode,
        "openai",
        429,
        json!({"error": {"type": "GoUsageLimitError", "message": "limit"}}),
    )
    .await;
    let response = app(state_with(&opencode.uri(), "openai", "glm-5"))
        .oneshot(plain_ask())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 402);
    assert_eq!(json_body(response).await["error"]["type"], "billing_error");

    // A cloud model of the local Ollama without a sign-in.
    let ollama = MockServer::start().await;
    mount_failure(
        &ollama,
        "openai",
        401,
        json!({"error": "unauthorized", "signin_url": "https://ollama.com/connect?x"}),
    )
    .await;
    let response = app(state_with(
        &format!("{}/v1", ollama.uri()),
        "openai",
        "gpt-oss:120b-cloud",
    ))
    .oneshot(plain_ask())
    .await
    .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let body = json_body(response).await;
    assert_eq!(body["error"]["type"], "authentication_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.ends_with("run `ollama signin`"), "{message}");
}

#[tokio::test]
async fn request_fields_reach_only_their_model_on_both_paths() {
    // ADR-029: pin one OpenRouter model to an endpoint without touching its neighbours.
    let openai = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                         "finish_reason": "stop"}]
        })))
        .mount(&openai)
        .await;
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
        .mount(&anthropic)
        .await;
    let pin = json!({"provider": {"only": ["primeintellect/flex"]}, "service_tier": "flex"});
    let file: ProvidersFile = serde_json::from_value(json!({"providers": [
        {"id": "or", "type": "openai", "base_url": openai.uri(), "api_key": "k",
         "models": {"claude-or-00000001": "qwen/qwen4-35b-a3b", "claude-or-00000002": "other"},
         "extra_body": {"service_tier": "auto", "x": 1},
         "model_extra_body": {"qwen/qwen4-35b-a3b": pin}},
        {"id": "an", "type": "anthropic", "base_url": anthropic.uri(), "api_key": "k",
         "models": {"claude-an-00000001": "m"},
         "modelExtraBody": {"m[1m]": {"provider": {"sort": "price"}}}}
    ]}))
    .unwrap();
    let state = AppState::new(
        ModelRouter::new(file).unwrap(),
        "local-token".into(),
        false,
        "user:inference".into(),
    )
    .unwrap();
    for model in [
        "claude-or-00000001",
        "claude-or-00000002",
        "claude-an-00000001",
    ] {
        let response = app(state.clone())
            .oneshot(post_messages(json!({
                "model": model, "max_tokens": 32,
                "messages": [{"role": "user", "content": "hi"}]
            })))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{model}");
    }
    let sent: Vec<Value> = posts(&openai)
        .await
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(sent[0]["provider"], pin["provider"]);
    // The model's fields over the provider's; the provider's own stay.
    assert_eq!(sent[0]["service_tier"], "flex");
    assert_eq!(sent[0]["x"], 1);
    assert!(sent[1].get("provider").is_none(), "{}", sent[1]);
    assert_eq!(sent[1]["service_tier"], "auto");
    let passed: Value = serde_json::from_slice(&posts(&anthropic).await[0].body).unwrap();
    assert_eq!(passed["provider"], json!({"sort": "price"}));
    assert_eq!(passed["model"], "m");
}

// ----- Вход через аккаунт (ADR-035) -----

use ctp_gateway::account::{Account, AccountKind, Secret};
use std::sync::Arc;

/// Провайдер со входом через аккаунт на заглушке: токен даёт `/token` того же сервера.
fn account_state(
    base_url: &str,
    account: &str,
    models: Value,
    secret: Secret,
    token_url: &str,
) -> AppState {
    let config = json!({"providers": [{
        "id": "p", "name": "P", "type": "openai", "base_url": base_url,
        "account": account, "models": models
    }]});
    let file: ProvidersFile = serde_json::from_value(config).unwrap();
    let mut router = ModelRouter::new(file).unwrap();
    let kind = AccountKind::parse(account).unwrap();
    router.providers[0].account = Some(Arc::new(
        Account::new(kind, secret, Box::new(|_| Ok(()))).with_token_url(token_url),
    ));
    AppState::new(router, "local-token".into(), false, "user:inference".into()).unwrap()
}

fn refresh_secret() -> Secret {
    Secret {
        refresh: Some("rt-test-1".into()),
        client: Some("client-1".into()),
        token: None,
    }
}

/// `/token` отдаёт по очереди эти access-токены.
async fn tokens_in_turn(server: &MockServer, tokens: &[&str]) {
    for (n, token) in tokens.iter().enumerate() {
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": token, "expires_in": 3600})),
            )
            .up_to_n_times(1)
            .with_priority(u8::try_from(n + 1).unwrap())
            .mount(server)
            .await;
    }
}

fn account_chat_ok() -> Value {
    json!({"id": "c", "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
           "finish_reason": "stop"}], "usage": {"prompt_tokens": 3, "completion_tokens": 1}})
}

fn ask_account(stream: bool) -> Request<Body> {
    post_messages(json!({
        "model": "claude-p-00000000", "max_tokens": 512, "stream": stream,
        "system": "You are Claude.",
        "messages": [{"role": "user", "content": "hi"}]
    }))
}

#[tokio::test]
async fn a_rejected_sign_in_token_is_refreshed_once_and_the_request_repeated() {
    let server = MockServer::start().await;
    tokens_in_turn(&server, &["at-first", "at-second"]).await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer at-first"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "expired"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer at-second"))
        .respond_with(ResponseTemplate::new(200).set_body_json(account_chat_ok()))
        .mount(&server)
        .await;
    let state = account_state(
        &server.uri(),
        "copilot",
        json!({"claude-p-00000000": "gpt-5.5"}),
        refresh_secret(),
        &format!("{}/token", server.uri()),
    );
    let response = app(state).oneshot(ask_account(false)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["content"][0]["text"], "ok");
    let refreshes = posts(&server)
        .await
        .iter()
        .filter(|r| r.url.path() == "/token")
        .count();
    assert_eq!(refreshes, 2);
}

#[tokio::test]
async fn a_second_401_reaches_claude_with_the_sign_in_hint_and_without_the_token() {
    let server = MockServer::start().await;
    tokens_in_turn(&server, &["at-secret-1", "at-secret-2"]).await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": {
            "message": "token at-secret-1 / at-secret-2 is not valid"}})))
        .mount(&server)
        .await;
    let state = account_state(
        &server.uri(),
        "copilot",
        json!({"claude-p-00000000": "gpt-5.5"}),
        refresh_secret(),
        &format!("{}/token", server.uri()),
    );
    let response = app(state).oneshot(ask_account(false)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = json_body(response).await;
    assert_eq!(body["error"]["type"], "authentication_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("Sign in again"), "{message}");
    assert!(!message.contains("at-secret"), "{message}");
    let provider_calls = posts(&server)
        .await
        .iter()
        .filter(|r| r.url.path() != "/token")
        .count();
    assert_eq!(provider_calls, 2, "one try and one repeat");
}

#[tokio::test]
async fn a_refused_refresh_never_reaches_the_provider() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .mount(&server)
        .await;
    let state = account_state(
        &format!("{}/v1", server.uri()),
        "chatgpt",
        json!({"claude-p-00000000": "gpt-6.2-sol"}),
        refresh_secret(),
        &format!("{}/token", server.uri()),
    );
    let response = app(state).oneshot(ask_account(true)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let message = json_body(response).await["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        message.contains("invalid_grant") && message.contains("Sign in again"),
        "{message}"
    );
    assert!(
        posts(&server)
            .await
            .iter()
            .all(|r| r.url.path() == "/token")
    );
}

/// Поток Responses: текст, вызов инструмента, итог с usage.
fn responses_sse() -> String {
    let events = [
        json!({"type": "response.created", "response": {}}),
        json!({"type": "response.output_text.delta", "delta": "Hel"}),
        json!({"type": "response.output_text.delta", "delta": "lo"}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {
            "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"p\":1}"}),
        json!({"type": "response.completed", "response": {"status": "completed",
            "output": [
                {"type": "message", "content": [{"type": "output_text", "text": "Hello"}]},
                {"type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{\"p\":1}"}
            ],
            "usage": {"input_tokens": 12, "output_tokens": 7}}}),
    ];
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

async fn chatgpt(server: &MockServer, sse: String) -> AppState {
    tokens_in_turn(server, &["at-chatgpt"]).await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer at-chatgpt"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(server)
        .await;
    account_state(
        &format!("{}/v1", server.uri()),
        "chatgpt",
        json!({"claude-p-00000000": "gpt-6.2-sol"}),
        refresh_secret(),
        &format!("{}/token", server.uri()),
    )
}

fn ask_with_tool(stream: bool) -> Request<Body> {
    post_messages(json!({
        "model": "claude-p-00000000", "max_tokens": 512, "stream": stream, "temperature": 0.5,
        "system": "You are Claude.",
        "messages": [{"role": "user", "content": "read it"}],
        "tools": [{"name": "read", "description": "Read", "input_schema": {"type": "object"}}]
    }))
}

#[tokio::test]
async fn chatgpt_gets_a_responses_request_and_its_stream_becomes_anthropic_events() {
    let server = MockServer::start().await;
    let state = chatgpt(&server, responses_sse()).await;
    let response = app(state).oneshot(ask_with_tool(true)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = text_body(response).await;

    let sent = posts(&server)
        .await
        .into_iter()
        .find(|r| r.url.path() == "/v1/responses")
        .unwrap();
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["instructions"], "You are Claude.");
    assert_eq!(
        body["input"][0]["content"][0],
        json!({"type": "input_text", "text": "read it"})
    );
    assert_eq!(body["tools"][0]["name"], "read");
    assert_eq!(
        (body["stream"].clone(), body["store"].clone()),
        (json!(true), json!(false))
    );
    for gone in [
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "messages",
    ] {
        assert!(body.get(gone).is_none(), "{gone}: {body}");
    }

    let order: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("event: "))
        .filter(|kind| *kind != "ping")
        .collect();
    assert_eq!(order.first(), Some(&"message_start"), "{text}");
    assert_eq!(order.last(), Some(&"message_stop"), "{text}");
    assert!(text.contains("\"text\":\"Hel\""), "{text}");
    assert!(
        text.contains("\"type\":\"tool_use\"") && text.contains("\"name\":\"read\""),
        "{text}"
    );
    assert!(text.contains("\"stop_reason\":\"tool_use\""), "{text}");
    assert!(text.contains("\"output_tokens\":7"), "{text}");
}

#[tokio::test]
async fn a_whole_answer_from_chatgpt_is_collected_from_its_stream() {
    let server = MockServer::start().await;
    let state = chatgpt(&server, responses_sse()).await;
    let response = app(state).oneshot(ask_with_tool(false)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let message = json_body(response).await;
    assert_eq!(message["content"][0]["text"], "Hello");
    assert_eq!(message["content"][1]["type"], "tool_use");
    assert_eq!(message["content"][1]["input"], json!({"p": 1}));
    assert_eq!(message["stop_reason"], "tool_use");
}

#[tokio::test]
async fn a_chatgpt_stream_without_completion_is_an_error_not_an_end() {
    let server = MockServer::start().await;
    let cut = json!({"type": "response.output_text.delta", "delta": "Hel"});
    let state = chatgpt(&server, format!("event: x\ndata: {cut}\n\n")).await;
    let text = text_body(app(state).oneshot(ask_account(true)).await.unwrap()).await;
    assert!(text.contains("event: error"), "{text}");
    assert!(!text.contains("\"stop_reason\":\"end_turn\""), "{text}");
}

#[tokio::test]
async fn a_spent_chatgpt_plan_window_is_a_429_that_claude_does_not_repeat() {
    let server = MockServer::start().await;
    tokens_in_turn(&server, &["at-chatgpt"]).await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"error": {
            "code": "subscription_sharing_usage_limit_exceeded",
            "message": "Plan limit reached"}})))
        .mount(&server)
        .await;
    let state = account_state(
        &format!("{}/v1", server.uri()),
        "chatgpt",
        json!({"claude-p-00000000": "gpt-6.2-sol"}),
        refresh_secret(),
        &format!("{}/token", server.uri()),
    );
    let response = app(state).oneshot(ask_account(true)).await.unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["x-should-retry"], "false");
    assert_eq!(
        json_body(response).await["error"]["type"],
        "rate_limit_error"
    );
}

#[tokio::test]
async fn copilot_sends_claude_to_messages_with_a_bearer_and_the_rest_to_chat_completions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m", "type": "message", "role": "assistant", "model": "claude-sonnet-5",
            "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(account_chat_ok()))
        .mount(&server)
        .await;
    let state = account_state(
        &server.uri(),
        "copilot",
        json!({"claude-p-00000000": "claude-sonnet-5", "claude-p-00000001": "gpt-5.5"}),
        Secret {
            token: Some("gho_test_token".into()),
            ..Default::default()
        },
        &format!("{}/token", server.uri()),
    );
    let mut claude = ask_account(false);
    claude.headers_mut().insert(
        "anthropic-beta",
        "interleaved-thinking-2025-05-14,claude-code-20250219"
            .parse()
            .unwrap(),
    );
    let response = app(state.clone()).oneshot(claude).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let other = post_messages(json!({
        "model": "claude-p-00000001", "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}]
    }));
    assert_eq!(
        app(state).oneshot(other).await.unwrap().status(),
        StatusCode::OK
    );

    let sent = posts(&server).await;
    let messages = sent
        .iter()
        .find(|r| r.url.path() == "/v1/messages")
        .unwrap();
    assert_eq!(messages.headers["authorization"], "Bearer gho_test_token");
    assert!(messages.headers.get("x-api-key").is_none());
    assert_eq!(
        messages.headers["anthropic-beta"],
        "interleaved-thinking-2025-05-14"
    );
    assert!(messages.headers.get("x-github-api-version").is_some());
    let chat = sent
        .iter()
        .find(|r| r.url.path() == "/chat/completions")
        .unwrap();
    assert_eq!(chat.headers["authorization"], "Bearer gho_test_token");
    assert_eq!(chat.headers["openai-intent"], "conversation-edits");
}
