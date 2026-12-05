---
type: Architecture View
title: LLM Request Path
description: How an LLM request moves from an ingress protocol through virtual-key authentication, the canonical IR, routing groups, provider accounts, plugins, and usage accounting.
kind: flow
timestamp: 2026-11-07T12:40:00Z
---

# LLM Request Path

An LLM request crosses authentication, protocol normalization, virtual-model resolution, routing-group selection, provider-account selection, an upstream adapter, and response translation. Routing and plugins see the canonical IR, not vendor payloads. Usage is recorded from the canonical response so accounting is protocol-independent.

```mermaid
flowchart LR
    Client[Client request] --> APIRoute[API gateway /v1 or /v1beta route]
    APIRoute --> LLMIn[LLM gateway in-process]
    LLMIn --> Auth[Virtual-key auth]
    Auth -->|anonymous local or key| Policy[Consumer + virtual-key policy]
    Policy --> Decode[Ingress protocol adapter]
    Decode --> IR[Canonical IR]
    IR --> RequestPlugins[LLM request plugins]
    RequestPlugins --> CacheHit{Response cache hit?}
    CacheHit -->|yes, non-streaming| Encode[Ingress protocol encoder]
    CacheHit -->|no| Route[Virtual model -> routing group]
    Route --> Plan[Priority rounds + strategy ranking]
    Plan --> Accounts[Provider account selection]
    Accounts --> ProviderPlugin[Provider-request plugin]
    ProviderPlugin --> Upstream[Provider adapter / upstream]
    Upstream --> Stream[Response or SSE stream]
    Stream --> ResponsePlugins[Response / stream plugins]
    ResponsePlugins --> FinalResponse[Final-response hooks]
    FinalResponse --> Encode
    FinalResponse -. store .-> CacheHit
    Encode --> ClientOut[Client response / stream]
    Stream --> Usage[(Usage, cost, request event)]
```

## Ingress

The supported OpenAI, Anthropic, and Gemini endpoint paths are exact API gateway routes to the `llm-gateway` service, which is tagged `llm:internal`. The API gateway calls the LLM router in-process; there is no separate public LLM listener. Global API plugins are skipped for this service, so HTTP edge policies such as CORS and IP restriction must be attached at service scope. See [ADR 0020](../adr/0020-route-llm-traffic-through-the-api-gateway.md).

The routes cover these paths:

| Path | Protocol | Notes |
|---|---|---|
| `POST /v1/chat/completions` | OpenAI Chat Completions | Streaming and non-streaming |
| `POST /v1/responses` | OpenAI Responses | `previous_response_id` requires an OpenAI Responses upstream |
| `POST /v1/messages` | Anthropic Messages | Streaming and non-streaming |
| `POST /v1/messages/count_tokens` | Anthropic | Uses a local Anthropic upstream when available, otherwise estimates |
| `GET /v1/models` | OpenAI or Anthropic | Shape inferred from headers/user agent |
| `GET /v1beta/models` | Gemini | Model list |
| `POST /v1beta/models/{model}:{action}` | Gemini | `generateContent`, `streamGenerateContent`, `countTokens` |

Vertex, Bedrock, and native Ollama are upstream-only adapters; clients keep using the four ingress protocols above. Azure OpenAI uses the OpenAI wire with a deployment-scoped base URL and `config_json` auth/query parameters.

## Steps

1. **Authenticate.** A virtual key is read from `Authorization: Bearer` or `X-API-Key`. No key is allowed on a loopback-local installation; a presented invalid or expired key is rejected. A successful key updates `last_used_at` asynchronously.
2. **Authorize.** Consumer policies and virtual-key permissions are additive: both must permit the requested model and provider. AI allowlists attached to a consumer group, virtual key, provider, model, or target are enforced when that identifier is known. The runtime keeps the original AI target id alongside each synthesised routing target so target-scoped allowlists survive nested model expansion. Virtual-key token/cost limits are checked against persisted usage plus pessimistic in-flight reservations before any upstream call. A request reserves estimated input tokens plus its `max_tokens` (or a 1024-token default) and a worst-case cost derived from candidate target pricing; the reservation is released when the request or stream ends. This closes the concurrent check-then-act window at the cost of rejecting some bursts near the limit. A malformed virtual-key permission document is treated as deny-all.
3. **Decode.** The ingress adapter decodes the vendor payload into the canonical `ChatRequest`. Unknown fields are preserved for same-protocol forwarding where possible.
4. **Request plugins.** The LLM plugin chain runs `on_request` for the request scope (virtual key, consumer, model, provider, global). A plugin can reject, rewrite the IR, short-circuit with a canonical response tagged `cache`, `synthetic`, or `termination`, or add response headers. Only a `cache` short-circuit sets `cache_status = "hit"` and zeroes billing usage. If a plugin rewrites the model, the model/provider allow-lists are re-checked against the effective model. A cached response is served only after those policy checks; JSON clients receive a JSON body and streaming clients receive protocol-native SSE replayed from the same canonical response.
5. **Resolve the virtual model.** `ai_models` and `ai_model_targets` resolve the client-facing name to a model or routing group. A missing model or an empty group is a `model_not_found` error.
6. **Plan.** The routing plan orders priority rounds; within a round, weighted targets form a cycle. A strategy (`priority`, `weighted`, `order`, `rotate`/`round_robin`, `manual`, `weight`, `fast`, `cheap`, `free`, `drain`, `expiring`, `usage`, `quota`, `smart`, `pace`, `intent`, `semantic`) can re-rank the non-fallback attempts. The fallback target is always last.
7. **Select a provider account.** The account pool filters disabled, cooled-down, quota-exhausted, and paced accounts. The strategy and session affinity choose a candidate. A virtual key can restrict allowed accounts.
8. **Provider plugin.** The provider-scoped plugin chain runs `on_provider_request` before the upstream call.
9. **Call the upstream.** The provider adapter encodes the IR into the target protocol. Provider `config_json.query` pairs are appended to the endpoint after the adapter builds it. A 401 triggers one forced OAuth refresh for an OAuth account. A retryable failure moves to the next target/account up to the attempt budget; a 429 or quota error puts the account on cooldown.
10. **Translate the response or stream.** A non-streamed response is decoded back into the IR, passed through `on_response`, and encoded into the ingress protocol. The host restores the captured billing usage before encoding, so a plugin cannot change the client-visible or billed usage. For a stream, the upstream events are transformed event-by-event through `on_stream_event`; terminal events are held, `on_stream_end` runs before the held terminal events are emitted, and `on_final_response` runs read-only after the terminal frames are encoded. The semantic cache uses `on_final_response` to store or replay the assembled response.
11. **Account and observe.** The host captures billing usage before the plugin chain and writes usage, host-computed cost, latency, status, provider, account, model, and finish reason asynchronously. OpenAI/Gemini usage that includes cached tokens in its input count is adjusted at cost time so cached tokens are billed only at the cache-read rate. The read-only `on_log` stage receives the host-computed `cost_micros`; a client disconnect records `499 client_disconnected` and runs `on_log` exactly once. PII masking can run in request, provider-request, response, and stream stages when configured. Cache hits still pass through the request policies that run before the cache lookup and are recorded as zero-upstream-token requests.

## Semantic routing

The `semantic` balancer strategy ranks non-fallback targets by the request text and the target's AI-native `semantic_description`:

- the request text is system blocks, message text, assistant text, and tool-result text, truncated to 8,000 characters,
- when `llm.semantic_embedding` is configured, prompt and target-description vectors come from an OpenAI-compatible `/embeddings` endpoint; successful vectors are cached with a TTL and the endpoint gets a 30-second failure cooldown,
- when embeddings are unavailable, unconfigured, or the circuit is open, routing falls back to the local 256-dimension lexical vector (lowercase words plus character trigrams) from `crates/llm_gateway/octra-llm-gateway/src/similarity.rs`,
- the score is `health + cosine * 100`, so a matching description dominates latency/failure/usage/price signals,
- descriptions are carried into `LlmRuntimeData::target_semantic_descriptions` only in AI-native mode; nested groups inherit a description unless a leaf overrides it,
- when embedding vectors are active, targets without a description/vector score by health rather than mixing embedding and lexical spaces,
- targets are never removed and the fallback stays last.

Embedding configuration is optional and local-first: `[llm.semantic_embedding]` accepts `base_url`, `model`, optional `auth_ref`, `timeout_ms`, and `cache_entries`. The default remains the local lexical approximation, and the embedding client never logs prompt text or vectors.

## Provider configuration

Provider `config_json` supports `wire`, `headers`, `auth_header`, `query`, `oauth`, and `cli`. The `query` object is validated at snapshot compile time and appended to every upstream URL after the protocol adapter builds it, preserving existing parameters. This covers gateways that require query parameters, for example Azure OpenAI:

```json
{
  "auth_header": "api-key",
  "query": {"api-version": "2024-10-21"}
}
```

with a deployment-scoped `base_url`.

Provider protocol presets map to the seven wire protocols and fill a default base URL when the record leaves it empty:

| Preset | Wire protocol | Default base URL |
|---|---|---|
| `ollama` | OpenAI | `http://127.0.0.1:11434/v1` |
| `ollama-native` / `ollama-chat-native` | Ollama native | `http://127.0.0.1:11434` |
| `vllm` | OpenAI | `http://127.0.0.1:8000/v1` |
| `lmstudio` / `lm-studio` | OpenAI | `http://127.0.0.1:1234/v1` |
| `groq` | OpenAI | `https://api.groq.com/openai/v1` |
| `openrouter` | OpenAI | `https://openrouter.ai/api/v1` |
| `deepseek` | OpenAI | `https://api.deepseek.com/v1` |
| `together` | OpenAI | `https://api.together.xyz/v1` |
| `fireworks` | OpenAI | `https://api.fireworks.ai/inference/v1` |
| `openai-compatible` | OpenAI | OpenAI default; set `base_url` |
| `claude` | Anthropic | Anthropic default |
| `google` | Gemini | Gemini default |
| `vertex` / `google-vertex` / `vertex-ai` | Vertex | `https://aiplatform.googleapis.com/v1` |
| `bedrock` / `aws-bedrock` / `bedrock-runtime` | Bedrock Converse | `https://bedrock-runtime.us-east-1.amazonaws.com` |
| `responses` | OpenAI Responses | OpenAI default |

`config_json.wire` can override the recorded protocol, including the aliases above. Vertex reuses the Gemini payload with publisher paths; Bedrock uses the Converse API with either a bearer Bedrock API key or SigV4 static credentials. Other vendor-specific event streams still require dedicated work.

Native Ollama (`ollama-native`) uses `POST /api/chat` for both streaming and non-streaming requests and is unauthenticated by default; a provider record can still opt into a header through `auth_ref` plus `config_json.auth_header`. Sampling fields map into `options`, images become bare-base64 `images` entries, tool arguments are objects, and tool-call ids are synthesized because the wire has none. Streams are newline-delimited JSON framed into canonical events, and the final `done: true` line supplies `prompt_eval_count`/`eval_count` usage and the finish reason. The plain `ollama` preset stays on the OpenAI-compatible `/v1` surface.

Bedrock SigV4 is configured per provider with reference-only credentials:

```json
{
  "sigv4": {
    "region": "us-east-1",
    "service": "bedrock",
    "access_key_ref": "env:AWS_ACCESS_KEY_ID",
    "secret_key_ref": "env:AWS_SECRET_ACCESS_KEY",
    "session_token_ref": "env:AWS_SESSION_TOKEN"
  }
}
```

`access_key_ref` and `secret_key_ref` are required; `session_token_ref` is optional. SigV4 signs the exact serialized request body and does not send a bearer token. The default remains a Bedrock API key.

## Response cache

The `semantic_cache` AI policy maps to the built-in `llm-semantic-cache` plugin at priority `-100`, so it runs after rate-limit, budget, prompt guard, prompt compression, audit, and think-tag request hooks. The plugin:

- computes an exact canonical key from the response-affecting request fields,
- optionally compares a local 256-dimension lexical vector (lowercase words plus character trigrams) against entries in the same scope,
- can call an OpenAI-compatible `/embeddings` endpoint when configured, falling back to the local vector on any failure,
- scopes entries by the effective model and, by default, the consumer and virtual key,
- stores final JSON responses and reconstructed streamed responses in a bounded TTL/LRU cache and persists the entry list in `plugin_state`,
- returns `X-Octra-Cache: hit` or `X-Octra-Cache: miss`; streaming hits are replayed as protocol-native SSE.

The default local vector is a lexical near-duplicate approximation, not a neural embedding; exact matching is the safe default (`similarity_threshold: 1.0`). Streamed responses are reconstructed from the events that reached the client, so failed or truncated streams are never cached. Responses whose `finish_reason` is not `stop` or `tool_calls` are not stored. A reversible PII response is marked by the redaction plugin and is not persisted; when reversible PII redaction is present, the semantic-cache plugin is removed from that chain entirely, including streaming requests. No prompt text is persisted.

## Failure semantics

- Invalid JSON: `400 invalid_request` in the ingress protocol's error shape.
- Missing/invalid virtual key: `401 invalid_api_key`.
- Model/provider not allowed: `403 model_forbidden` / `provider_forbidden`.
- Virtual-key token/cost limit: `429 virtual_key_limit_exceeded`.
- No route/group/target: `404 model_not_found` or a no-provider error.
- Account exhausted/cooling: the next candidate; if none, `503 account_unavailable`.
- Secret reference missing: `502 secret_unavailable` and fall through to the next target.
- Upstream failure: the next retryable target; otherwise the last error is returned in the ingress error shape.
- Cache miss or cache lookup failure: the normal upstream path; a cached response never bypasses model/provider policy, and streaming cache hits are replayed as SSE.

## Drift instrument

Drift caught by: the protocol fixtures in `crates/llm_gateway/octra-llm-protocol/tests/fixtures.rs`, the data-plane tests in `crates/llm_gateway/octra-llm-gateway/tests/data_plane.rs`, the semantic-cache tests in `crates/llm_gateway/octra-llm-plugin-builtin/src/semantic_cache.rs`, the stream accumulator/replay tests in `crates/llm_gateway/octra-llm-gateway/src/data_plane/stream.rs`, the routing/similarity tests in `crates/llm_gateway/octra-llm-gateway/src/routing.rs` and `crates/llm_gateway/octra-llm-gateway/src/similarity.rs`, the provider query tests in `crates/llm_gateway/octra-llm-gateway/src/config.rs` and `crates/llm_gateway/octra-llm-gateway/src/upstream.rs`, and inspection of `crates/llm_gateway/octra-llm-gateway/src/data_plane/`, `routing.rs`, `accounts.rs`, and `crates/llm_gateway/octra-llm-plugin-types/src/lib.rs`. A future fixture should assert the same request through all four ingress protocols and all supported strategies.
