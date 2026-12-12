//! ChatGPT по подписке (ADR-035) отвечает только Responses API. Здесь — перевод готового тела
//! chat completions в Responses и событий Responses в куски chat completions: перевод
//! Anthropic ↔ chat completions, лесенка капризов (`adapt`) и имена инструментов остаются
//! одни на всех провайдеров.

use crate::upstream::Failure;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

/// Тело chat completions → тело Responses. Без `max_tokens`, `temperature`, `top_p`,
/// `stop` и `stream_options`: подписка их не принимает; всегда `stream` и без хранения.
pub fn request(chat: &Value) -> Value {
    let mut out = Map::new();
    out.insert("model".into(), chat["model"].clone());
    let mut instructions: Vec<String> = Vec::new();
    let mut input: Vec<Value> = Vec::new();
    for message in chat["messages"].as_array().into_iter().flatten() {
        let content = &message["content"];
        match message["role"].as_str().unwrap_or("") {
            // System-сообщения подписка отвергает: их место — `instructions`.
            "system" | "developer" => {
                let text = text_of(content);
                if !text.is_empty() {
                    instructions.push(text);
                }
            }
            "user" => input.push(json!({
                "type": "message",
                "role": "user",
                "content": user_parts(content),
            })),
            "assistant" => {
                let text = text_of(content);
                if !text.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call["id"],
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"].as_str().unwrap_or("{}"),
                    }));
                }
            }
            "tool" => input.push(json!({
                "type": "function_call_output",
                "call_id": message["tool_call_id"],
                "output": text_of(content),
            })),
            _ => {}
        }
    }
    if !instructions.is_empty() {
        out.insert("instructions".into(), json!(instructions.join("\n\n")));
    }
    out.insert("input".into(), Value::Array(input));
    let tools: Vec<Value> = chat["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            let function = tool.get("function")?;
            let mut out = json!({
                "type": "function",
                "name": function.get("name")?,
                "parameters": function.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object"})),
            });
            if let Some(description) = function.get("description") {
                out["description"] = description.clone();
            }
            if let Some(strict) = function.get("strict") {
                out["strict"] = strict.clone();
            }
            Some(out)
        })
        .collect();
    if !tools.is_empty() {
        out.insert("tools".into(), Value::Array(tools));
        match chat.get("tool_choice") {
            Some(Value::String(choice)) => {
                out.insert("tool_choice".into(), json!(choice));
            }
            Some(choice) if choice["function"]["name"].is_string() => {
                out.insert(
                    "tool_choice".into(),
                    json!({"type": "function", "name": choice["function"]["name"]}),
                );
            }
            _ => {}
        }
        if let Some(parallel) = chat.get("parallel_tool_calls") {
            out.insert("parallel_tool_calls".into(), parallel.clone());
        }
    }
    if let Some(effort) = chat.get("reasoning_effort").and_then(Value::as_str) {
        out.insert("reasoning".into(), json!({"effort": effort}));
    }
    out.insert("stream".into(), json!(true));
    out.insert("store".into(), json!(false));
    Value::Object(out)
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn user_parts(content: &Value) -> Value {
    let Value::Array(parts) = content else {
        return json!([{"type": "input_text", "text": text_of(content)}]);
    };
    Value::Array(
        parts
            .iter()
            .filter_map(|part| match part["type"].as_str() {
                Some("text") => Some(json!({"type": "input_text", "text": part["text"]})),
                Some("image_url") => Some(json!({
                    "type": "input_image",
                    "image_url": part["image_url"]["url"],
                })),
                _ => None,
            })
            .collect(),
    )
}

/// События потока Responses → куски chat completions для `StreamTranslator`.
#[derive(Default)]
pub struct Chunks {
    /// ID элемента вызова инструмента → его номер в `tool_calls`.
    calls: HashMap<String, usize>,
    /// Вызовы, аргументы которых уже пришли кусками.
    streamed: HashSet<String>,
}

impl Chunks {
    /// Отказ посреди потока — `Err` со статусом и текстом провайдера.
    pub fn on_event(&mut self, event: &Value) -> Result<Vec<Value>, (u16, String)> {
        let item_key = |event: &Value| {
            event["item_id"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("#{}", event["output_index"]))
        };
        Ok(match event["type"].as_str().unwrap_or("") {
            "response.output_text.delta" => vec![delta(json!({"content": event["delta"]}))],
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                vec![delta(json!({"reasoning_content": event["delta"]}))]
            }
            "response.output_item.added" if event["item"]["type"] == "function_call" => {
                let item = &event["item"];
                let key = item["id"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("#{}", event["output_index"]));
                let index = self.calls.len();
                self.calls.insert(key, index);
                vec![delta(json!({"tool_calls": [{
                    "index": index,
                    "id": item["call_id"],
                    "type": "function",
                    "function": {"name": item["name"], "arguments": ""},
                }]}))]
            }
            "response.function_call_arguments.delta" => {
                let key = item_key(event);
                let Some(&index) = self.calls.get(&key) else {
                    return Ok(Vec::new());
                };
                self.streamed.insert(key);
                vec![delta(json!({"tool_calls": [{
                    "index": index, "function": {"arguments": event["delta"]},
                }]}))]
            }
            // Аргументы пришли целиком, без кусков.
            "response.function_call_arguments.done" => {
                let key = item_key(event);
                match self.calls.get(&key) {
                    Some(&index) if !self.streamed.contains(&key) => {
                        vec![delta(json!({"tool_calls": [{
                            "index": index, "function": {"arguments": event["arguments"]},
                        }]}))]
                    }
                    _ => Vec::new(),
                }
            }
            "response.completed" | "response.incomplete" => vec![json!({
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": finish_reason(&event["response"], !self.calls.is_empty()),
                }],
                "usage": usage(&event["response"]),
            })],
            "response.failed" => return Err(failure(&event["response"]["error"])),
            "error" => return Err(failure(event.get("error").unwrap_or(event))),
            _ => Vec::new(),
        })
    }
}

fn delta(delta: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
}

fn finish_reason(response: &Value, called: bool) -> &'static str {
    if response["status"] == "incomplete" {
        return match response["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => "length",
            _ => "content_filter",
        };
    }
    if called { "tool_calls" } else { "stop" }
}

fn usage(response: &Value) -> Value {
    let usage = &response["usage"];
    json!({
        "prompt_tokens": usage["input_tokens"].as_u64().unwrap_or(0),
        "completion_tokens": usage["output_tokens"].as_u64().unwrap_or(0),
        "prompt_tokens_details": {
            "cached_tokens": usage["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
        },
    })
}

/// Статус отказа по его коду (коды SIWC — errors-and-recovery): лимиты — 429, перегрузка —
/// 503, вход — 401, план или доступ — 403, неподдерживаемое в запросе — 400, прочее — 500.
/// Отказ не 5xx Claude Code не повторяет. Текст — тело ошибки как есть: по нему
/// `error::classify` и `no_retry` решают, что сказать Claude.
fn failure(error: &Value) -> (u16, String) {
    let code = error["code"].as_str().unwrap_or("");
    let has = |part: &str| code.contains(part);
    let status = if has("limit") || has("quota") {
        429
    } else if has("unavailable") || has("overloaded") {
        503
    } else if has("invalid_user") {
        401
    } else if has("not_eligible") || has("not_supported") || has("not_authorized") {
        403
    } else if has("unsupported") {
        400
    } else {
        500
    };
    (status, json!({"error": error}).to_string())
}

/// Неструйный запрос клиента: поток провайдера целиком, итог — как ответ chat completions.
pub(crate) async fn collect(upstream: reqwest::Response) -> Result<Value, Failure> {
    let mut source = upstream.bytes_stream().eventsource();
    while let Some(event) = source.next().await {
        let event = event.map_err(|exc| Failure::Body(format!("upstream stream: {exc}")))?;
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            continue;
        };
        match value["type"].as_str().unwrap_or("") {
            "response.completed" | "response.incomplete" => {
                return Ok(to_chat(&value["response"]));
            }
            "response.failed" | "error" => {
                let error = if value["type"] == "error" {
                    value.get("error").unwrap_or(&value)
                } else {
                    &value["response"]["error"]
                };
                let (status, text) = failure(error);
                return Err(Failure::Status {
                    status,
                    text,
                    retry_after: None,
                    raw: None,
                });
            }
            _ => {}
        }
    }
    Err(Failure::Body(
        "upstream stream ended before the answer was finished".into(),
    ))
}

/// Итоговый объект Responses → ответ chat completions.
pub fn to_chat(response: &Value) -> Value {
    let (mut text, mut reasoning, mut calls) = (String::new(), String::new(), Vec::new());
    for item in response["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if part["type"] == "output_text" {
                        text.push_str(part["text"].as_str().unwrap_or(""));
                    }
                }
            }
            Some("function_call") => calls.push(json!({
                "id": item["call_id"],
                "type": "function",
                "function": {"name": item["name"], "arguments": item["arguments"]},
            })),
            Some("reasoning") => {
                for part in item["summary"].as_array().into_iter().flatten() {
                    reasoning.push_str(part["text"].as_str().unwrap_or(""));
                }
            }
            _ => {}
        }
    }
    let mut message = json!({"role": "assistant", "content": text});
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    let called = !calls.is_empty();
    if called {
        message["tool_calls"] = Value::Array(calls);
    }
    json!({
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason(response, called)}],
        "usage": usage(response),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_body_becomes_a_responses_body() {
        let chat = json!({
            "model": "gpt-6.2-sol",
            "max_completion_tokens": 4096,
            "temperature": 0.2,
            "stream": true,
            "stream_options": {"include_usage": true},
            "reasoning_effort": "high",
            "messages": [
                {"role": "system", "content": "You are Claude."},
                {"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]},
                {"role": "assistant", "content": "calling", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "read", "arguments": "{\"p\":1}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "file text"}
            ],
            "tools": [{"type": "function", "function": {"name": "read", "description": "Read", "parameters": {"type": "object"}}}],
            "tool_choice": "auto",
            "parallel_tool_calls": true
        });
        let body = request(&chat);
        assert_eq!(body["instructions"], "You are Claude.");
        assert_eq!(
            body["input"][0]["content"][0],
            json!({"type": "input_text", "text": "look"})
        );
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(body["input"][1]["content"][0]["type"], "output_text");
        assert_eq!(
            body["input"][2],
            json!({
                "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{\"p\":1}"
            })
        );
        assert_eq!(
            body["input"][3],
            json!({
                "type": "function_call_output", "call_id": "call_1", "output": "file text"
            })
        );
        assert_eq!(
            body["tools"][0],
            json!({
                "type": "function", "name": "read", "description": "Read", "parameters": {"type": "object"}
            })
        );
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert_eq!(
            (body["stream"].clone(), body["store"].clone()),
            (json!(true), json!(false))
        );
        for gone in [
            "max_completion_tokens",
            "temperature",
            "stream_options",
            "messages",
        ] {
            assert!(body.get(gone).is_none(), "{gone}: {body}");
        }
    }

    #[test]
    fn stream_events_become_chat_chunks() {
        let mut chunks = Chunks::default();
        let mut all = Vec::new();
        for event in [
            json!({"type": "response.created", "response": {}}),
            json!({"type": "response.output_text.delta", "delta": "Hi"}),
            json!({"type": "response.output_item.added", "output_index": 1,
                   "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"p\""}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": ":1}"}),
            json!({"type": "response.function_call_arguments.done", "item_id": "fc_1", "arguments": "{\"p\":1}"}),
            json!({"type": "response.completed", "response": {"status": "completed",
                   "usage": {"input_tokens": 12, "output_tokens": 7, "input_tokens_details": {"cached_tokens": 4}}}}),
        ] {
            all.extend(chunks.on_event(&event).unwrap());
        }
        assert_eq!(all.len(), 5, "{all:?}");
        assert_eq!(all[0]["choices"][0]["delta"]["content"], "Hi");
        assert_eq!(
            all[1]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "call_1"
        );
        assert_eq!(
            all[3]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            ":1}"
        );
        assert_eq!(all[4]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(all[4]["usage"]["prompt_tokens"], 12);
        assert_eq!(all[4]["usage"]["prompt_tokens_details"]["cached_tokens"], 4);
    }

    #[test]
    fn whole_arguments_without_deltas_are_not_lost_and_failures_carry_the_code() {
        let mut chunks = Chunks::default();
        chunks
            .on_event(
                &json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "function_call", "id": "fc_9", "call_id": "c", "name": "n"}}),
            )
            .unwrap();
        let done = chunks
            .on_event(&json!({"type": "response.function_call_arguments.done", "item_id": "fc_9", "arguments": "{}"}))
            .unwrap();
        assert_eq!(
            done[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{}"
        );

        let (status, text) = chunks
            .on_event(&json!({"type": "response.failed", "response": {"error": {
                "code": "subscription_sharing_usage_limit_exceeded", "message": "plan limit"}}}))
            .unwrap_err();
        assert_eq!(status, 429);
        assert!(crate::error::no_retry(&text), "{text}");
        // Нет подходящего плана посреди потока — 403, а не 500, который Claude Code повторил бы.
        let code = |code: &str| {
            Chunks::default()
                .on_event(
                    &json!({"type": "response.failed", "response": {"error": {"code": code}}}),
                )
                .unwrap_err()
                .0
        };
        assert_eq!(code("subscription_sharing_user_not_eligible"), 403);
        assert_eq!(code("subscription_sharing_invalid_user"), 401);
        assert_eq!(code("subscription_sharing_unsupported_capability"), 400);
        assert_eq!(code("subscription_sharing_usage_unavailable"), 503);
        assert_eq!(code("server_error"), 500);
    }

    #[test]
    fn final_response_becomes_a_chat_completion() {
        let chat = to_chat(&json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "think"}]},
                {"type": "message", "content": [{"type": "output_text", "text": "Hel"}, {"type": "output_text", "text": "lo"}]}
            ],
            "usage": {"input_tokens": 3, "output_tokens": 2}
        }));
        let choice = &chat["choices"][0];
        assert_eq!(choice["message"]["content"], "Hello");
        assert_eq!(choice["message"]["reasoning_content"], "think");
        assert_eq!(choice["finish_reason"], "length");
        assert_eq!(chat["usage"]["completion_tokens"], 2);
    }
}
