//! Native Ollama `/api/chat` responses and error envelopes.

use octra_llm_core::{
    AssistantContent, ChatResponse, FinishReason, GatewayError, Map, Message, ProtocolError,
    ProtocolResult, Reasoning, Role, Usage, Value,
};
use serde_json::json;

use super::request::decode_arguments;
use crate::common::{SseFrame, sse_data_frame};

pub fn decode_response(value: Value) -> ProtocolResult<ChatResponse> {
    let object = value
        .as_object()
        .ok_or_else(|| ProtocolError::new("response body must be a JSON object"))?;

    if let Some(error) = object.get("error") {
        return Err(ProtocolError::new(format!(
            "upstream returned an error: {}",
            error_message(error)
        )));
    }

    let model = object
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let id = response_id(object);
    let message = decode_message(object)?;
    let has_tool_calls = message
        .assistant
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall { .. }));
    let finish_reason = finish_reason(
        object.get("done_reason").and_then(Value::as_str),
        has_tool_calls,
    );
    let usage = decode_usage(object);
    let reasoning = message.assistant.iter().find_map(|block| match block {
        AssistantContent::Reasoning { text, .. } if !text.is_empty() => Some(Reasoning {
            text: text.clone(),
            signature: None,
            encrypted: Vec::new(),
        }),
        _ => None,
    });

    Ok(ChatResponse {
        id,
        model,
        message,
        finish_reason,
        usage,
        reasoning,
        programmatic: None,
        extra: response_extra(object),
    })
}

fn error_message(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Native Ollama has no response id; `created_at` is the only stable
/// discriminator it reports.
fn response_id(object: &Map<String, Value>) -> String {
    let created_at = object
        .get("created_at")
        .and_then(Value::as_str)
        .unwrap_or("chat");
    format!("ollama-{created_at}")
}

fn decode_message(object: &Map<String, Value>) -> ProtocolResult<Message> {
    let message = object
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| ProtocolError::new("response has no message"))?;
    let mut assistant = Vec::new();

    if let Some(thinking) = message
        .get("thinking")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        assistant.push(AssistantContent::Reasoning {
            text: thinking.to_string(),
            signature: None,
        });
    }
    let text = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };
    if !text.is_empty() {
        assistant.push(AssistantContent::Text { text });
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, call) in calls.iter().enumerate() {
            let function = call.get("function").cloned().unwrap_or(Value::Null);
            assistant.push(AssistantContent::ToolCall {
                id: format!("call_{index}"),
                name: function
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                arguments: decode_arguments(function.get("arguments")),
                kind: None,
            });
        }
    }

    Ok(Message {
        role: Role::Assistant,
        content: None,
        assistant,
        tool_results: Vec::new(),
        name: None,
        extra: Map::new(),
    })
}

/// `done_reason` only distinguishes `stop` and `length`; tool use is signalled
/// by the presence of tool calls in the message.
pub fn finish_reason(done_reason: Option<&str>, has_tool_calls: bool) -> FinishReason {
    match done_reason {
        Some("length") => FinishReason::Length,
        Some("stop") | None => {
            if has_tool_calls {
                FinishReason::ToolCalls
            } else {
                FinishReason::Stop
            }
        }
        _ => {
            if has_tool_calls {
                FinishReason::ToolCalls
            } else {
                FinishReason::Other
            }
        }
    }
}

pub fn done_reason(reason: &FinishReason) -> &'static str {
    match reason {
        FinishReason::Length => "length",
        FinishReason::Stop
        | FinishReason::ToolCalls
        | FinishReason::ContentFilter
        | FinishReason::Refusal
        | FinishReason::Pause
        | FinishReason::Other => "stop",
    }
}

pub fn decode_usage(object: &Map<String, Value>) -> Usage {
    Usage {
        input_tokens: object
            .get("prompt_eval_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: object
            .get("eval_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        cache_read_included_in_input: false,
    }
}

fn response_extra(object: &Map<String, Value>) -> Map<String, Value> {
    let mut extra = Map::new();
    for key in [
        "created_at",
        "done",
        "done_reason",
        "total_duration",
        "load_duration",
        "prompt_eval_duration",
        "eval_duration",
    ] {
        if let Some(value) = object.get(key) {
            extra.insert(key.to_string(), value.clone());
        }
    }
    extra
}

pub fn encode_response(response: &ChatResponse) -> ProtocolResult<Value> {
    let mut message = Map::new();
    message.insert("role".to_string(), json!("assistant"));
    message.insert("content".to_string(), json!(response.text()));

    let reasoning = response
        .reasoning
        .as_ref()
        .map(|reasoning| reasoning.text.clone())
        .or_else(|| {
            let text = response
                .message
                .assistant
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Reasoning { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            (!text.is_empty()).then_some(text)
        });
    if let Some(reasoning) = reasoning
        && !reasoning.is_empty()
    {
        message.insert("thinking".to_string(), json!(reasoning));
    }

    let calls: Vec<Value> = response
        .message
        .assistant
        .iter()
        .filter_map(|block| match block {
            AssistantContent::ToolCall {
                name, arguments, ..
            } => Some(json!({
                "function": {
                    "name": name,
                    "arguments": encode_arguments(arguments),
                }
            })),
            _ => None,
        })
        .collect();
    if !calls.is_empty() {
        message.insert("tool_calls".to_string(), Value::Array(calls));
    }

    let mut object = Map::new();
    object.insert("model".to_string(), json!(response.model));
    if let Some(created_at) = response.extra.get("created_at") {
        object.insert("created_at".to_string(), created_at.clone());
    }
    object.insert("message".to_string(), Value::Object(message));
    object.insert("done".to_string(), json!(true));
    object.insert(
        "done_reason".to_string(),
        json!(done_reason(&response.finish_reason)),
    );
    object.insert(
        "prompt_eval_count".to_string(),
        json!(response.usage.input_tokens),
    );
    object.insert(
        "eval_count".to_string(),
        json!(response.usage.output_tokens),
    );
    Ok(Value::Object(object))
}

fn encode_arguments(arguments: &Value) -> Value {
    match arguments {
        Value::Object(map) if map.len() == 1 && map.contains_key("__raw_arguments") => map
            .get("__raw_arguments")
            .cloned()
            .unwrap_or_else(|| json!({})),
        Value::String(text) => json!(text),
        other => other.clone(),
    }
}

pub fn error_body(error: &GatewayError) -> Value {
    // Native Ollama uses a single string error member.
    let message = error
        .upstream_body
        .as_ref()
        .and_then(|body| body.get("error"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.message.clone());
    json!({"error": message})
}

pub fn error_frames(error: &GatewayError) -> Vec<SseFrame> {
    // Native ingress is not exposed; the shared stream trait carries SSE
    // frames, so an error line is rendered as a data frame here.
    vec![sse_data_frame(&error_body(error))]
}
