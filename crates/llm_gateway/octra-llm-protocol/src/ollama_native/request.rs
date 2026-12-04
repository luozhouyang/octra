//! Native Ollama `/api/chat` request to/from canonical IR.

use std::collections::HashMap;

use octra_llm_core::{
    AssistantContent, Attachment, AttachmentData, ChatRequest, ContentPart, FunctionDefinition,
    Map, Message, ProtocolError, ProtocolResult, Role, SystemPrompt, Tool, ToolCallKind,
    UserContent, Value,
};
use serde_json::json;

/// Top-level native fields understood by the adapter. Every other field is
/// preserved in `ChatRequest::extra` for same-protocol forwarding.
const KNOWN_FIELDS: [&str; 8] = [
    "model",
    "messages",
    "stream",
    "tools",
    "options",
    "format",
    "think",
    "keep_alive",
];

/// Option keys with a canonical IR meaning. Everything else stays in
/// `extra.ollama_options`.
const KNOWN_OPTIONS: [&str; 6] = [
    "temperature",
    "top_p",
    "top_k",
    "num_predict",
    "stop",
    "seed",
];

pub fn decode_request(value: Value) -> ProtocolResult<ChatRequest> {
    let object = value
        .as_object()
        .ok_or_else(|| ProtocolError::new("request body must be a JSON object"))?;

    let model = object
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| ProtocolError::new("missing string field `model`"))?
        .to_string();

    let messages = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| ProtocolError::new("missing array field `messages`"))?;

    let mut system = SystemPrompt::default();
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        if let Some(message) = decode_message(message, &mut system)? {
            converted.push(message);
        }
    }
    if converted.is_empty() {
        return Err(ProtocolError::new(
            "`messages` must contain at least one message",
        ));
    }
    // Tool results carry only the tool name, so link them back to the
    // assistant call that produced them. Native Ollama has no call ids of its
    // own; the synthesized ids make native-to-OpenAI forwarding coherent.
    let mut call_ids: HashMap<String, String> = HashMap::new();
    for message in &mut converted {
        match message.role {
            Role::Assistant => {
                for block in &message.assistant {
                    if let AssistantContent::ToolCall { id, name, .. } = block {
                        call_ids.insert(name.clone(), id.clone());
                    }
                }
            }
            Role::Tool => {
                for result in &mut message.tool_results {
                    if let Some(name) = &result.name
                        && let Some(id) = call_ids.get(name)
                    {
                        result.tool_call_id = id.clone();
                    }
                }
            }
            _ => {}
        }
    }

    let mut request = ChatRequest::new(model, converted);
    request.system = system;
    request.stream = object.get("stream").and_then(Value::as_bool);

    if let Some(tools) = object.get("tools").and_then(Value::as_array) {
        request.tools = tools.iter().filter_map(decode_tool).collect();
    }

    if let Some(options) = object.get("options").and_then(Value::as_object) {
        request.temperature = options.get("temperature").and_then(Value::as_f64);
        request.top_p = options.get("top_p").and_then(Value::as_f64);
        request.top_k = options
            .get("top_k")
            .and_then(Value::as_u64)
            .map(|value| value.min(u32::MAX as u64) as u32);
        request.max_tokens = options
            .get("num_predict")
            .and_then(Value::as_u64)
            .map(|value| value.min(u32::MAX as u64) as u32);
        request.stop = decode_stop(options.get("stop"));
        if let Some(seed) = options.get("seed") {
            request.extra.insert("seed".to_string(), seed.clone());
        }
        let mut unknown = Map::new();
        for (key, value) in options {
            if !KNOWN_OPTIONS.contains(&key.as_str()) {
                unknown.insert(key.clone(), value.clone());
            }
        }
        if !unknown.is_empty() {
            request
                .extra
                .insert("ollama_options".to_string(), Value::Object(unknown));
        }
    }

    if let Some(format) = object.get("format") {
        request.response_format = Some(format_to_ir(format));
        request
            .extra
            .insert("ollama_format".to_string(), format.clone());
    }
    if let Some(think) = object.get("think") {
        // `think` may be a boolean or a level string; keep the raw value and
        // only surface levels the canonical `reasoning_effort` can hold.
        if let Some(level) = think.as_str() {
            request.reasoning_effort = Some(level.to_string());
        }
        request.extra.insert("think".to_string(), think.clone());
    }
    if let Some(keep_alive) = object.get("keep_alive") {
        request
            .extra
            .insert("keep_alive".to_string(), keep_alive.clone());
    }

    for (key, value) in object {
        if !KNOWN_FIELDS.contains(&key.as_str()) {
            request.extra.insert(key.clone(), value.clone());
        }
    }

    Ok(request)
}

fn decode_message(value: &Value, system: &mut SystemPrompt) -> ProtocolResult<Option<Message>> {
    let object = value
        .as_object()
        .ok_or_else(|| ProtocolError::new("each message must be an object"))?;
    let role = object
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| ProtocolError::new("each message needs a string `role`"))?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut extra = Map::new();
    for (key, value) in object {
        if !matches!(
            key.as_str(),
            "role" | "content" | "images" | "tool_calls" | "tool_name" | "thinking"
        ) {
            extra.insert(key.clone(), value.clone());
        }
    }

    match role {
        "system" | "developer" => {
            let text = decode_text(object.get("content"));
            if !text.is_empty() {
                system.blocks.push(text);
            }
            Ok(None)
        }
        "user" => {
            let mut parts = Vec::new();
            let text = decode_text(object.get("content"));
            if !text.is_empty() {
                parts.push(ContentPart::text(text));
            }
            parts.extend(decode_images(object.get("images"))?);
            if parts.is_empty() {
                parts.push(ContentPart::text(""));
            }
            Ok(Some(Message {
                role: Role::User,
                content: Some(UserContent::from_parts(parts)),
                assistant: Vec::new(),
                tool_results: Vec::new(),
                name,
                extra,
            }))
        }
        "assistant" => {
            let mut message = Message {
                role: Role::Assistant,
                content: None,
                assistant: Vec::new(),
                tool_results: Vec::new(),
                name,
                extra,
            };
            if let Some(thinking) = object
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                message.assistant.push(AssistantContent::Reasoning {
                    text: thinking.to_string(),
                    signature: None,
                });
            }
            let text = decode_text(object.get("content"));
            if !text.is_empty() {
                message.assistant.push(AssistantContent::Text { text });
            }
            if let Some(calls) = object.get("tool_calls").and_then(Value::as_array) {
                for (index, call) in calls.iter().enumerate() {
                    message.assistant.push(decode_tool_call(call, index));
                }
            }
            Ok(Some(message))
        }
        "tool" => {
            let tool_name = object
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            Ok(Some(Message {
                role: Role::Tool,
                content: None,
                assistant: Vec::new(),
                tool_results: vec![octra_llm_core::ToolResult {
                    // Native Ollama only carries the tool name; the IR id is
                    // derived from it.
                    tool_call_id: tool_name.clone(),
                    name: Some(tool_name),
                    content: UserContent::text(decode_text(object.get("content"))),
                    is_error: false,
                }],
                name: None,
                extra,
            }))
        }
        other => Err(ProtocolError::new(format!(
            "unsupported message role `{other}`"
        ))),
    }
}

/// Native message content is a string; arrays of text parts are accepted for
/// tolerance because some compatible servers return them.
fn decode_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .map(str::to_string)
                    .or_else(|| part.get("text").and_then(Value::as_str).map(str::to_string))
            })
            .collect(),
        _ => String::new(),
    }
}

fn decode_images(images: Option<&Value>) -> ProtocolResult<Vec<ContentPart>> {
    let Some(images) = images.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut parts = Vec::with_capacity(images.len());
    for image in images {
        let raw = image
            .as_str()
            .ok_or_else(|| ProtocolError::new("`images` entries must be strings"))?;
        parts.push(ContentPart::Image(decode_image(raw)));
    }
    Ok(parts)
}

fn decode_image(raw: &str) -> Attachment {
    if let Some(data_url) = raw.strip_prefix("data:")
        && let Some((meta, data)) = data_url.split_once(',')
    {
        let media_type = meta
            .split(';')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or("image/png")
            .to_string();
        return Attachment {
            media_type,
            data: Some(AttachmentData::Base64 {
                data: data.to_string(),
            }),
            url: None,
            name: None,
            extra: Map::new(),
        };
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Attachment {
            media_type: "image/png".to_string(),
            data: None,
            url: Some(raw.to_string()),
            name: None,
            extra: Map::new(),
        };
    }
    Attachment {
        media_type: "image/png".to_string(),
        data: Some(AttachmentData::Base64 {
            data: raw.to_string(),
        }),
        url: None,
        name: None,
        extra: Map::new(),
    }
}

fn decode_tool_call(call: &Value, index: usize) -> AssistantContent {
    let function = call.get("function").cloned().unwrap_or(Value::Null);
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    AssistantContent::ToolCall {
        // Native Ollama has no call id; derive a stable one per position.
        id: format!("call_{index}"),
        name,
        arguments: decode_arguments(function.get("arguments")),
        kind: None,
    }
}

pub(super) fn decode_arguments(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Object(_)) | Some(Value::Array(_)) => value.cloned().unwrap_or(json!({})),
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                return json!({});
            }
            serde_json::from_str(text)
                .unwrap_or_else(|_| json!({ "__raw_arguments": text.clone() }))
        }
        _ => json!({}),
    }
}

fn decode_stop(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn decode_tool(tool: &Value) -> Option<Tool> {
    let function = tool.get("function")?;
    Some(Tool::function(FunctionDefinition {
        name: function.get("name")?.as_str()?.to_string(),
        description: function
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        parameters: function.get("parameters").cloned(),
        strict: function.get("strict").and_then(Value::as_bool),
    }))
}

pub fn encode_request(request: &ChatRequest) -> ProtocolResult<Value> {
    let mut object = Map::new();
    object.insert("model".to_string(), json!(request.model));

    // Tool results only carry a tool name, so resolve ids back to names from
    // the assistant turns before serializing.
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for message in &request.messages {
        for block in &message.assistant {
            if let AssistantContent::ToolCall { id, name, .. } = block {
                tool_names.insert(id.clone(), name.clone());
            }
        }
    }

    let mut messages = Vec::new();
    if !request.system.is_empty() {
        messages.push(json!({
            "role": "system",
            "content": request.system.blocks.join("\n\n"),
        }));
    }
    for message in &request.messages {
        encode_message(message, &tool_names, &mut messages)?;
    }
    object.insert("messages".to_string(), Value::Array(messages));

    let tools: Vec<Value> = request
        .tools
        .iter()
        .filter(|tool| tool.kind == ToolCallKind::Function)
        .filter_map(|tool| tool.function.as_ref())
        .map(|function| {
            let mut spec = Map::new();
            spec.insert("type".to_string(), json!("function"));
            spec.insert("function".to_string(), encode_function(function));
            Value::Object(spec)
        })
        .collect();
    if !tools.is_empty() {
        object.insert("tools".to_string(), Value::Array(tools));
    }

    let mut options = Map::new();
    if let Some(temperature) = request.temperature {
        options.insert("temperature".to_string(), json!(temperature));
    }
    if let Some(top_p) = request.top_p {
        options.insert("top_p".to_string(), json!(top_p));
    }
    if let Some(top_k) = request.top_k {
        options.insert("top_k".to_string(), json!(top_k));
    }
    if let Some(max_tokens) = request.max_tokens {
        options.insert("num_predict".to_string(), json!(max_tokens));
    }
    if !request.stop.is_empty() {
        options.insert("stop".to_string(), json!(request.stop));
    }
    if let Some(seed) = request.extra.get("seed") {
        options.insert("seed".to_string(), seed.clone());
    }
    if let Some(Value::Object(extra_options)) = request.extra.get("ollama_options") {
        for (key, value) in extra_options {
            options.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    if !options.is_empty() {
        object.insert("options".to_string(), Value::Object(options));
    }

    if let Some(format) = &request.response_format {
        object.insert("format".to_string(), format_from_ir(format));
    } else if let Some(format) = request.extra.get("ollama_format") {
        object.insert("format".to_string(), format.clone());
    }
    if let Some(think) = request.extra.get("think") {
        object.insert("think".to_string(), think.clone());
    } else if let Some(effort) = &request.reasoning_effort
        && let Some(value) = think_value(effort)
    {
        object.insert("think".to_string(), value);
    }
    if let Some(keep_alive) = request.extra.get("keep_alive") {
        object.insert("keep_alive".to_string(), keep_alive.clone());
    }
    if let Some(stream) = request.stream {
        object.insert("stream".to_string(), json!(stream));
    }

    for (key, value) in &request.extra {
        if matches!(
            key.as_str(),
            "seed" | "think" | "keep_alive" | "ollama_options" | "ollama_format"
        ) {
            continue;
        }
        object.entry(key.clone()).or_insert_with(|| value.clone());
    }

    Ok(Value::Object(object))
}

/// `format` is either `"json"` or a JSON schema object. The IR stores the
/// OpenAI `response_format` shape, so both directions are normalized here.
fn format_to_ir(format: &Value) -> Value {
    match format {
        Value::String(text) if text == "json" => json!({"type": "json_object"}),
        Value::Object(_) => json!({
            "type": "json_schema",
            "json_schema": {"name": "ollama_response", "schema": format},
        }),
        other => other.clone(),
    }
}

fn format_from_ir(format: &Value) -> Value {
    match format.get("type").and_then(Value::as_str) {
        Some("json_object") => json!("json"),
        Some("json_schema") => format
            .get("json_schema")
            .and_then(|schema| schema.get("schema"))
            .cloned()
            .unwrap_or_else(|| json!("json")),
        _ => format.clone(),
    }
}

fn think_value(effort: &str) -> Option<Value> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "low" | "medium" | "high" => Some(json!(effort.trim().to_ascii_lowercase())),
        "none" | "off" | "false" => Some(json!(false)),
        "true" => Some(json!(true)),
        _ => None,
    }
}

fn encode_function(function: &FunctionDefinition) -> Value {
    let mut spec = Map::new();
    spec.insert("name".to_string(), json!(function.name));
    if let Some(description) = &function.description {
        spec.insert("description".to_string(), json!(description));
    }
    if let Some(parameters) = &function.parameters {
        spec.insert("parameters".to_string(), parameters.clone());
    }
    if let Some(strict) = function.strict {
        spec.insert("strict".to_string(), json!(strict));
    }
    Value::Object(spec)
}

fn encode_message(
    message: &Message,
    tool_names: &HashMap<String, String>,
    out: &mut Vec<Value>,
) -> ProtocolResult<()> {
    match message.role {
        Role::System | Role::Developer => {
            let text = text_of(message.content.as_ref());
            out.push(json!({"role": "system", "content": text}));
        }
        Role::User => {
            let (content, images) = encode_user_content(message.content.as_ref());
            let mut object = Map::new();
            object.insert("role".to_string(), json!("user"));
            object.insert("content".to_string(), content);
            if !images.is_empty() {
                object.insert("images".to_string(), Value::Array(images));
            }
            if let Some(name) = &message.name {
                object.insert("name".to_string(), json!(name));
            }
            out.push(Value::Object(object));
        }
        Role::Assistant => {
            let text = message
                .assistant
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            let reasoning = message
                .assistant
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Reasoning { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            let mut object = Map::new();
            object.insert("role".to_string(), json!("assistant"));
            object.insert("content".to_string(), json!(text));
            if !reasoning.is_empty() {
                object.insert("thinking".to_string(), json!(reasoning));
            }
            let calls: Vec<Value> = message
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
                object.insert("tool_calls".to_string(), Value::Array(calls));
            }
            out.push(Value::Object(object));
        }
        Role::Tool if message.tool_results.is_empty() => {
            let (content, images) = encode_user_content(message.content.as_ref());
            let mut object = Map::new();
            object.insert("role".to_string(), json!("user"));
            object.insert("content".to_string(), content);
            if !images.is_empty() {
                object.insert("images".to_string(), Value::Array(images));
            }
            out.push(Value::Object(object));
        }
        Role::Tool => {
            for result in &message.tool_results {
                let text = text_of(Some(&result.content));
                let name = result
                    .name
                    .clone()
                    .or_else(|| tool_names.get(&result.tool_call_id).cloned())
                    .unwrap_or_else(|| result.tool_call_id.clone());
                // `/api/chat` has no tool_call_id; `tool_name` is the only
                // native link back to the assistant tool call.
                out.push(json!({
                    "role": "tool",
                    "content": text,
                    "tool_name": name,
                }));
            }
        }
    }
    Ok(())
}

fn text_of(content: Option<&UserContent>) -> String {
    content
        .map(|content| {
            content
                .parts
                .iter()
                .filter_map(ContentPart::as_text)
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn encode_user_content(content: Option<&UserContent>) -> (Value, Vec<Value>) {
    let Some(content) = content else {
        return (json!(""), Vec::new());
    };
    if let Some(text) = content.as_text() {
        return (json!(text), Vec::new());
    }
    let mut text = String::new();
    let mut images = Vec::new();
    for part in &content.parts {
        match part {
            ContentPart::Text { text: value, .. } => text.push_str(value),
            ContentPart::Reasoning { text: value, .. } => text.push_str(value),
            ContentPart::Image(image) => match (&image.data, &image.url) {
                (Some(AttachmentData::Base64 { data }), _) => images.push(json!(data)),
                // Native Ollama takes bare base64; direct URLs are forwarded
                // for servers that support remote images.
                (_, Some(url)) => images.push(json!(url)),
                _ => {}
            },
            // `/api/chat` has no file part.
            ContentPart::File(_) | ContentPart::Unsupported { .. } => {}
        }
    }
    (json!(text), images)
}

fn encode_arguments(arguments: &Value) -> Value {
    match arguments {
        Value::Object(map) if map.len() == 1 && map.contains_key("__raw_arguments") => map
            .get("__raw_arguments")
            .cloned()
            .unwrap_or_else(|| json!({})),
        Value::String(text) => json!(text),
        // Native tool arguments are objects, never JSON strings.
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_arguments_are_objects_not_strings() {
        let request = ChatRequest::new(
            "m",
            vec![Message {
                role: Role::Assistant,
                content: None,
                assistant: vec![AssistantContent::ToolCall {
                    id: "call_0".into(),
                    name: "f".into(),
                    arguments: json!({"city": "Paris"}),
                    kind: None,
                }],
                tool_results: Vec::new(),
                name: None,
                extra: Map::new(),
            }],
        );
        let body = encode_request(&request).unwrap();
        assert_eq!(
            body["messages"][0]["tool_calls"][0]["function"]["arguments"],
            json!({"city": "Paris"})
        );
    }

    #[test]
    fn tool_results_use_the_tool_name() {
        let request = ChatRequest::new(
            "m",
            vec![
                Message {
                    role: Role::Assistant,
                    content: None,
                    assistant: vec![AssistantContent::ToolCall {
                        id: "call_1".into(),
                        name: "get_weather".into(),
                        arguments: json!({}),
                        kind: None,
                    }],
                    tool_results: Vec::new(),
                    name: None,
                    extra: Map::new(),
                },
                Message {
                    role: Role::Tool,
                    content: None,
                    assistant: Vec::new(),
                    tool_results: vec![octra_llm_core::ToolResult {
                        tool_call_id: "call_1".into(),
                        name: None,
                        content: UserContent::text("sunny"),
                        is_error: false,
                    }],
                    name: None,
                    extra: Map::new(),
                },
            ],
        );
        let body = encode_request(&request).unwrap();
        assert_eq!(body["messages"][1]["tool_name"], "get_weather");
        assert!(body["messages"][1].get("tool_call_id").is_none());
    }
}
