//! Native Ollama `/api/chat` adapter.
//!
//! This is deliberately separate from the `ollama` preset, which drives the
//! OpenAI-compatible `/v1` surface. Native Ollama has no request ids, its
//! sampling fields live under `options`, images are bare base64 strings and
//! streams are NDJSON.
//!
//! Lossy mappings (documented where implemented):
//! - Tool call ids do not exist; ids are synthesized for the IR and tool
//!   results are linked by `tool_name` (their `is_error` flag is dropped).
//! - `tool_choice`, `parallel_tool_calls`, `user` and provider tools have no
//!   native field and are dropped.
//! - Files are not accepted by `/api/chat`; only images are forwarded.
//! - Usage reports prompt/eval token counts only, with no cache breakdown.

pub mod request;
pub mod response;
pub mod stream;
