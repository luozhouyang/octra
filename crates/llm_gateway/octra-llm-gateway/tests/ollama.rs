//! End-to-end native Ollama `/api/chat` path: OpenAI ingress, native wire
//! upstream, NDJSON upstream streaming, SSE downstream.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

/// A native Ollama non-streaming chat response.
fn ollama_chat_response() -> Value {
    json!({
        "model": "llama3.2:3b",
        "created_at": "2024-11-20T12:00:00Z",
        "message": {
            "role": "assistant",
            "content": "Hello from Ollama",
        },
        "done": true,
        "done_reason": "stop",
        "prompt_eval_count": 11,
        "eval_count": 7,
    })
}

fn ollama_tool_response() -> Value {
    json!({
        "model": "llama3.2:3b",
        "created_at": "2024-11-20T12:00:00Z",
        "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "function": {
                    "name": "get_weather",
                    "arguments": {"city": "Paris"},
                }
            }],
        },
        "done": true,
        "done_reason": "stop",
        "prompt_eval_count": 20,
        "eval_count": 5,
    })
}

/// NDJSON as native Ollama streams it: one object per line, no `data:` prefix
/// and no `[DONE]` sentinel.
fn ollama_text_stream() -> String {
    concat!(
        "{\"model\":\"llama3.2:3b\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"Hello \"},\"done\":false}\n",
        "{\"model\":\"llama3.2:3b\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"from Ollama\"},\"done\":false}\n",
        "{\"model\":\"llama3.2:3b\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,",
        "\"done_reason\":\"stop\",\"prompt_eval_count\":11,\"eval_count\":7}\n"
    )
    .to_string()
}

fn ollama_upstream(request: Captured) -> axum::response::Response {
    if request.body.get("stream").and_then(Value::as_bool) == Some(true) {
        ndjson_response(ollama_text_stream())
    } else {
        json_response(ollama_chat_response())
    }
}

async fn ollama_harness(
    handler: fn(Captured) -> axum::response::Response,
) -> (Harness, MockUpstream) {
    let harness = Harness::new().await;
    let upstream = MockUpstream::start_open(&harness.config, handler).await;
    let provider = harness
        .provider(
            "ollama-native",
            "ollama_native",
            &upstream.base_url,
            "none",
            0,
        )
        .await;
    harness.route_to("octra-ollama", &[(provider, 0, 1)]).await;
    (harness, upstream)
}

#[tokio::test]
async fn ollama_native_non_streaming_request_reaches_api_chat() {
    let (harness, upstream) = ollama_harness(ollama_upstream).await;

    let (status, _, body) = post_json(
        harness.data_router(),
        COMPLETION_PATH,
        &[],
        openai_body("octra-ollama", false),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "Hello from Ollama"
    );
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(body["usage"]["prompt_tokens"], 11);
    assert_eq!(body["usage"]["completion_tokens"], 7);
    // Clients see the requested virtual model, not the upstream model.
    assert_eq!(body["model"], "octra-ollama");

    let request = &upstream.requests()[0];
    assert_eq!(request.path, "/api/chat");
    assert!(request.query.is_none(), "{:?}", request.query);
    // Native Ollama is unauthenticated by default.
    assert_eq!(request.header("authorization"), None);
    assert_eq!(request.header("api-key"), None);
    assert_eq!(request.body["model"], "m");
    assert_eq!(request.body["messages"][0]["content"], "hello");
    assert_eq!(request.body["stream"], false);

    let usage = wait_for_usage(&harness.storage, 1).await;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].status_code, Some(200));
    assert_eq!(usage[0].input_tokens, 11);
    assert_eq!(usage[0].output_tokens, 7);
    assert_eq!(usage[0].protocol.as_deref(), Some("openai"));
}

#[tokio::test]
async fn ollama_native_tool_calls_use_object_arguments() {
    let (harness, upstream) = ollama_harness(|_| json_response(ollama_tool_response())).await;

    let (status, _, body) = post_json(
        harness.data_router(),
        COMPLETION_PATH,
        &[],
        openai_body("octra-ollama", false),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(
        body["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "get_weather"
    );
    // OpenAI ingress receives arguments as a JSON string.
    assert_eq!(
        body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
        "{\"city\":\"Paris\"}"
    );
    let request = &upstream.requests()[0];
    assert_eq!(request.path, "/api/chat");
}

#[tokio::test]
async fn ollama_native_streaming_reaches_the_client_as_sse() {
    let (harness, upstream) = ollama_harness(ollama_upstream).await;
    let mut body = openai_body("octra-ollama", true);
    body["stream_options"] = json!({"include_usage": true});

    let (status, headers, text) = send(
        harness.data_router(),
        axum::http::Method::POST,
        COMPLETION_PATH,
        &[],
        Some(body),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    // Native NDJSON upstream, SSE downstream.
    assert_eq!(headers["content-type"], "text/event-stream");
    assert!(text.contains("chat.completion.chunk"));
    assert!(text.contains("\"content\":\"Hello \""));
    assert!(text.contains("\"content\":\"from Ollama\""));
    assert_eq!(
        text.matches("\"finish_reason\":\"stop\"").count(),
        1,
        "exactly one finish event: {text}"
    );
    assert_eq!(
        text.matches("\"prompt_tokens\":11").count(),
        1,
        "exactly one usage event: {text}"
    );
    assert!(text.trim_end().ends_with("data: [DONE]"));

    let request = &upstream.requests()[0];
    assert_eq!(request.path, "/api/chat");
    assert_eq!(request.body["stream"], true);

    let usage = wait_for_usage(&harness.storage, 1).await;
    assert_eq!(usage[0].input_tokens, 11);
    assert_eq!(usage[0].output_tokens, 7);
    assert_eq!(usage[0].protocol.as_deref(), Some("openai"));
}

#[tokio::test]
async fn ollama_native_error_body_maps_to_the_ingress_error_shape() {
    let (harness, _upstream) = ollama_harness(|_| {
        json_status(
            StatusCode::NOT_FOUND,
            json!({"error": "model 'missing' not found"}),
        )
    })
    .await;

    let (status, _, body) = post_json(
        harness.data_router(),
        COMPLETION_PATH,
        &[],
        openai_body("octra-ollama", false),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    // The native `{"error": "..."}` body is forwarded as the ingress error
    // envelope, keeping the upstream status and message.
    assert_eq!(body["error"]["type"], "upstream_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("not found"),
        "{body}"
    );
}
