//! Native Ollama NDJSON streaming.
//!
//! Each line of the upstream body is one JSON object. There is no `data:`
//! prefix and no `[DONE]` sentinel; the final object carries `done: true`
//! together with the token counts.
//!
//! Frames are decoded into canonical events. Tool calls arrive complete, so a
//! start/delta pair is emitted for each one so ingress encoders can render
//! incremental tool calls.

use std::collections::HashMap;

use octra_llm_core::{
    FinishReason, ProtocolError, ProtocolResult, StreamEvent, ToolCallKind, Usage, Value,
};
use serde_json::json;

use super::response::{decode_usage, done_reason, finish_reason};
use crate::{SseFrame, StreamDecoder, StreamEncoder, sse_data_frame};

/// Bound on an incomplete NDJSON line. A hostile or broken upstream must not
/// grow the buffer without limit by never sending a newline.
const DEFAULT_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Incremental newline-delimited JSON framer.
#[derive(Debug)]
pub struct NdjsonFramer {
    buffer: Vec<u8>,
    max_line_bytes: usize,
    overflowed: bool,
}

impl Default for NdjsonFramer {
    fn default() -> Self {
        Self {
            buffer: Vec::new(),
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            overflowed: false,
        }
    }
}

impl NdjsonFramer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_line_bytes(max_line_bytes: usize) -> Self {
        Self {
            max_line_bytes: max_line_bytes.max(1),
            ..Self::default()
        }
    }

    /// Whether a line exceeded the buffer limit and was dropped. Callers must
    /// treat this as a stream failure.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Appends a chunk and returns every line completed by it. A line that
    /// pushes the buffer past the limit yields `Err` and marks the framer
    /// overflowed.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Result<String, String>> {
        if self.overflowed {
            return Vec::new();
        }
        self.buffer.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=position).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            match String::from_utf8(line) {
                Ok(text) => lines.push(Ok(text)),
                Err(_) => lines.push(Err("upstream stream line is not valid UTF-8".to_string())),
            }
        }
        if self.buffer.len() > self.max_line_bytes {
            self.overflowed = true;
            self.buffer.clear();
            lines.push(Err(format!(
                "upstream stream line exceeded {} bytes",
                self.max_line_bytes
            )));
        }
        lines
    }
}

#[derive(Debug, Default)]
pub struct Decoder {
    started: bool,
    finish: Option<FinishReason>,
    usage_emitted: bool,
    saw_tool_calls: bool,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_start(&mut self, id: String, model: String, out: &mut Vec<StreamEvent>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(StreamEvent::MessageStart { id, model });
    }
}

impl StreamDecoder for Decoder {
    fn decode_chunk(&mut self, data: &str) -> ProtocolResult<Vec<StreamEvent>> {
        let mut out = Vec::new();
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(out);
        }
        let value: Value = serde_json::from_str(trimmed)?;

        if let Some(error) = value.get("error") {
            return Err(ProtocolError::new(format!(
                "upstream error: {}",
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| error.as_str())
                    .unwrap_or("unknown")
            )));
        }

        let model = value
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let created_at = value
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("chat");
        let id = format!("ollama-{created_at}");
        self.ensure_start(id, model, &mut out);

        if let Some(message) = value.get("message").and_then(Value::as_object) {
            if let Some(thinking) = message
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                out.push(StreamEvent::ReasoningDelta {
                    text: thinking.to_string(),
                });
            }
            if let Some(text) = message
                .get("content")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                out.push(StreamEvent::TextDelta {
                    text: text.to_string(),
                });
            }
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                for (index, call) in calls.iter().enumerate() {
                    let function = call.get("function").cloned().unwrap_or(Value::Null);
                    let name = function
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if name.is_empty() {
                        continue;
                    }
                    self.saw_tool_calls = true;
                    out.push(StreamEvent::ToolCallStart {
                        index,
                        id: format!("call_{index}"),
                        name,
                        kind: ToolCallKind::Function,
                    });
                    out.push(StreamEvent::ToolCallDelta {
                        index,
                        arguments: tool_arguments(function.get("arguments")),
                    });
                }
            }
        }

        if value.get("done").and_then(Value::as_bool) == Some(true) {
            if !self.usage_emitted
                && (value.get("prompt_eval_count").is_some() || value.get("eval_count").is_some())
            {
                self.usage_emitted = true;
                out.push(StreamEvent::Usage(decode_usage(
                    value.as_object().expect("checked above"),
                )));
            }
            if self.finish.is_none() {
                let reason = finish_reason(
                    value.get("done_reason").and_then(Value::as_str),
                    self.saw_tool_calls,
                );
                self.finish = Some(reason);
                out.push(StreamEvent::Finish { reason });
            }
        }

        Ok(out)
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        if self.finish.is_some() {
            return Vec::new();
        }
        self.finish = Some(FinishReason::Stop);
        vec![StreamEvent::Finish {
            reason: FinishReason::Stop,
        }]
    }
}

fn tool_arguments(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => "{}".to_string(),
    }
}

/// Encodes canonical events as native Ollama NDJSON chunks.
///
/// The gateway does not expose a native Ollama ingress; clients always receive
/// SSE. This encoder exists so stream dispatch stays total and so a cached
/// response can be replayed through the same trait. Each frame carries one
/// NDJSON object; a native HTTP ingress would write `frame.data` plus a
/// newline instead of the SSE rendering used by [`SseFrame`].
#[derive(Debug)]
pub struct Encoder {
    model: String,
    finished: bool,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    tool_names: HashMap<usize, String>,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub fn new() -> Self {
        Self {
            model: String::new(),
            finished: false,
            finish_reason: None,
            usage: None,
            tool_names: HashMap::new(),
        }
    }

    fn chunk(&self, message: Value) -> SseFrame {
        sse_data_frame(&json!({
            "model": self.model,
            "message": message,
            "done": false,
        }))
    }

    fn final_frame(&self) -> SseFrame {
        let mut object = serde_json::Map::new();
        object.insert("model".to_string(), json!(self.model));
        object.insert(
            "message".to_string(),
            json!({"role": "assistant", "content": ""}),
        );
        object.insert("done".to_string(), json!(true));
        object.insert(
            "done_reason".to_string(),
            json!(done_reason(
                self.finish_reason.as_ref().unwrap_or(&FinishReason::Stop)
            )),
        );
        if let Some(usage) = &self.usage {
            object.insert("prompt_eval_count".to_string(), json!(usage.input_tokens));
            object.insert("eval_count".to_string(), json!(usage.output_tokens));
        }
        sse_data_frame(&Value::Object(object))
    }
}

impl StreamEncoder for Encoder {
    fn encode(&mut self, event: &StreamEvent) -> ProtocolResult<Vec<SseFrame>> {
        let frames = match event {
            StreamEvent::MessageStart { model, .. } => {
                self.model = model.clone();
                vec![self.chunk(json!({"role": "assistant", "content": ""}))]
            }
            StreamEvent::TextDelta { text } => {
                vec![self.chunk(json!({"role": "assistant", "content": text}))]
            }
            StreamEvent::ReasoningDelta { text } => {
                vec![self.chunk(json!({"role": "assistant", "content": "", "thinking": text}))]
            }
            StreamEvent::ReasoningSignatureDelta { .. } => Vec::new(),
            StreamEvent::ToolCallStart { index, name, .. } => {
                // Native chunks carry complete tool calls, so the name is
                // buffered until the matching arguments delta arrives.
                self.tool_names.insert(*index, name.clone());
                Vec::new()
            }
            StreamEvent::ToolCallDelta { index, arguments } => {
                let name = self.tool_names.get(index).cloned().unwrap_or_default();
                let arguments: Value =
                    serde_json::from_str(arguments).unwrap_or_else(|_| json!(arguments));
                vec![self.chunk(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "function": {"name": name, "arguments": arguments},
                    }],
                }))]
            }
            StreamEvent::ProviderToolStart { .. } | StreamEvent::ProviderToolResult { .. } => {
                Vec::new()
            }
            StreamEvent::Usage(usage) => {
                self.usage = Some(usage.clone());
                Vec::new()
            }
            StreamEvent::Finish { reason } => {
                self.finish_reason = Some(*reason);
                Vec::new()
            }
            StreamEvent::Error(error) => super::response::error_frames(error),
        };
        Ok(frames)
    }

    fn finish(&mut self) -> ProtocolResult<Vec<SseFrame>> {
        if self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
        if self.finish_reason.is_none() {
            self.finish_reason = Some(FinishReason::Stop);
        }
        Ok(vec![self.final_frame()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &str = concat!(
        "{\"model\":\"llama3.2\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"It is \"},\"done\":false}\n",
        "{\"model\":\"llama3.2\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"sunny.\",\"thinking\":\"Let me \"},\"done\":false}\n",
        "{\"model\":\"llama3.2\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"\",\"thinking\":\"check.\"},\"done\":false}\n",
        "{\"model\":\"llama3.2\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"\",\"tool_calls\":[",
        "{\"function\":{\"name\":\"get_weather\",\"arguments\":{\"city\":\"Paris\"}}}]},\"done\":false}\n",
        "{\"model\":\"llama3.2\",\"created_at\":\"2024-11-20T12:00:00Z\",",
        "\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,",
        "\"done_reason\":\"stop\",\"prompt_eval_count\":42,\"eval_count\":17}\n"
    );

    fn decode_all(chunks: &[&[u8]]) -> Vec<StreamEvent> {
        let mut framer = NdjsonFramer::new();
        let mut decoder = Decoder::new();
        let mut events = Vec::new();
        for chunk in chunks {
            for line in framer.push(chunk) {
                let line = line.expect("framed line");
                events.extend(decoder.decode_chunk(&line).unwrap());
            }
        }
        events.extend(decoder.finish());
        events
    }

    #[test]
    fn decodes_text_reasoning_tool_calls_and_usage() {
        let events = decode_all(&[STREAM.as_bytes()]);
        assert_eq!(
            events[0],
            StreamEvent::MessageStart {
                id: "ollama-2024-11-20T12:00:00Z".into(),
                model: "llama3.2".into(),
            }
        );
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "It is sunny.");
        let reasoning: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ReasoningDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, "Let me check.");
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ToolCallStart { id, name, .. }
                if id == "call_0" && name == "get_weather"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ToolCallDelta { arguments, .. }
                if arguments == r#"{"city":"Paris"}"#
        )));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, StreamEvent::Usage(_)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, StreamEvent::Finish { .. }))
                .count(),
            1
        );
        assert!(events.contains(&StreamEvent::Finish {
            reason: FinishReason::ToolCalls
        }));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Usage(usage) if usage.input_tokens == 42 && usage.output_tokens == 17
        )));
    }

    #[test]
    fn frames_lines_across_every_chunk_boundary() {
        let bytes = STREAM.as_bytes();
        for split in 0..=bytes.len() {
            let events = decode_all(&[&bytes[..split], &bytes[split..]]);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, StreamEvent::Finish { .. }))
                    .count(),
                1,
                "split at {split}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, StreamEvent::Usage(_)))
                    .count(),
                1,
                "split at {split}"
            );
        }
        // One byte at a time is the worst case for incremental framing.
        let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
        let events = decode_all(&chunks);
        assert!(events.contains(&StreamEvent::Finish {
            reason: FinishReason::ToolCalls
        }));
    }

    #[test]
    fn rejects_oversized_lines() {
        let mut framer = NdjsonFramer::with_max_line_bytes(16);
        assert!(framer.push(b"{\"message\":\"0123").is_empty());
        let lines = framer.push(b"4567890123456789\"}");
        assert!(framer.overflowed());
        assert!(lines.iter().any(|line| line.is_err()));
        assert!(framer.push(b"{\"done\":true}\n").is_empty());
    }

    #[test]
    fn error_lines_become_protocol_errors() {
        let mut decoder = Decoder::new();
        let error = decoder
            .decode_chunk(r#"{"error":"model not found"}"#)
            .unwrap_err();
        assert!(error.message.contains("model not found"));
    }
}
