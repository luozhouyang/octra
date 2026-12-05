---
type: ADR
title: Model the MCP gateway as a Kong-style aggregator
description: Front many MCP servers behind one /mcp endpoint with Streamable HTTP ingress, stdio or HTTP upstreams, session binding, namespaced tools, API-key authentication, consumer/group/default tool ACLs, and invocation audit.
owner: luozhouyang
status: Proposed
timestamp: 2026-11-07T12:40:00Z
---

# 0014. Model the MCP gateway as a Kong-style aggregator

## Context

Octra's MCP gateway lets MCP clients use many upstream MCP servers through one local endpoint. The reference is Kong's AI MCP Proxy: Kong can front an existing MCP server, expose a managed MCP listener, aggregate tools from multiple definitions, authenticate callers with its auth plugins, enforce ACLs, and emit observability for MCP traffic.

Kong's proxy has several modes: `passthrough-listener` (proxy an upstream MCP server), `conversion-listener` (convert REST/OpenAPI operations into MCP tools), `conversion-only` (define tools without serving them), and `listener` (aggregate tools by tag). Kong's AI Gateway 2.x also describes an `upstream-server` mode. Its ACL model supports default and per-tool rules, consumer and consumer-group identity, and (in newer versions) CEL expressions.

Octra's scope is narrower: it fronts upstream MCP servers and aggregates their tools. It does not convert arbitrary REST APIs into MCP tools in v0.1. The code already implements the passthrough/aggregation half and extends it with stdio upstreams, which Kong's HTTP-oriented proxy does not cover.

## Decision

We will model the MCP gateway as a Kong-style aggregator with Octra's local-first constraints:

- Expose the global `/mcp` endpoint plus per-server endpoints at `/mcp/<name>` or a configured `route_path`; a scoped endpoint aggregates only that server (or a listener's sources) and anchors sessions to it. POST carries JSON-RPC requests and notifications; GET holds an SSE channel for keepalives and server-initiated notifications; DELETE terminates the session.
- Evaluate Kong-style CEL `allow_when`/`deny_when` expressions at the server tier: deny wins, allow requires a match, non-matching or failed evaluation fails closed, and per-tool static ACL rows override the server tier.
- Support OIDC auth strategies per server or as a default: validate Bearer JWTs against a configured JWKS or OIDC discovery document, validate opaque tokens through RFC 7662 introspection, enforce issuer/audience/expiry/scope checks, and map claims to consumer identity, username, and group names. Fall back to MCP API keys when no strategy is selected.
- Support upstream transports `http` (Streamable HTTP) and `stdio` (one child process per server, newline-delimited JSON-RPC, request-id correlation through oneshot channels, kill-on-drop).
- Model each server with a Kong-shaped `type`: `passthrough-listener`, `listener`, `upstream-server`, `conversion-listener`, or `conversion-only`. A listener may list `sources`; an empty list means every enabled upstream/passthrough server. Conversion servers generate HTTP tools from an inline or fetched OpenAPI 3.x JSON/YAML document.
- Implement the MCP JSON-RPC methods `initialize`, `ping`, `tools/list`, and `tools/call`; accept notifications and return `202` when no reply is required. Negotiate protocol versions `2025-06-18`, `2025-03-26`, and `2024-11-05`.
- Forward upstream server-initiated notifications over the client GET SSE channel, scoped to the session/listener. On `notifications/tools/list_changed`, refresh the server catalog (500 ms debounce) and publish a gateway-originated change notification.
- Create an Octra session on `initialize`, return it in `Mcp-Session-Id`, and require the header on every later request except `initialize`. The session row is persisted so a restart can still answer `DELETE`.
- Namespace every upstream tool as `<server>__<tool>`. `tools/list` returns only enabled tools whose server is enabled and whose ACL allows the caller. `tools/call` parses the namespace, resolves the server and tool, re-checks enablement and ACL, then calls the upstream.
- Authenticate data-plane callers with MCP API keys (`Authorization: Bearer` or `X-API-Key`); keys are stored as a display prefix plus SHA-256 hash. When no keys exist, the loopback-local default remains open.
- Enforce two-tier ACLs: non-empty per-tool rows override the server default, otherwise server-default rows apply, otherwise the open-local default remains. Within a tier, an explicit consumer row wins, then matching consumer-group rows with deny-wins, then the tier default row. Callers resolve their consumer groups at authentication time.
- Persist one invocation row per tool call, including denials and unknown tools when the owning server can be identified, with request id, status, duration, consumer, and error.
- Manage upstream connections lazily, keyed by the full server definition; retry a retryable failed call once after restarting the connection; drop every live connection on runtime reload.
- Expose control endpoints under `/api/v1/mcp/*` for servers, tools, sessions, invocations, keys, and ACLs, plus a refresh action that re-runs discovery.

**Not adopted in v0.1:**

- OpenAPI 3.1-only schema constructs, recursive/cyclic external schemas, multipart `encoding` metadata, nested `deepObject` deeper than one level, and `file:` external references.
- Kong auth plugins beyond OIDC JWKS/discovery/introspection and Octra MCP API keys; no private_key_jwt, mTLS, revocation, or token acquisition.
- Kong's plugin-based MCP proxy model. Octra's MCP gateway is a first-class router; API and LLM plugin chains do not run on MCP traffic.
- Resource/prompt subscription notifications, stdio server-initiated requests (`sampling`, `roots`), notification replay/persistence, session sharing between gateway instances, and structured output.
- Non-HTTP upstream protocols beyond stdio (for example WebSocket or gRPC).

## Rejected alternatives

- **One endpoint per upstream server** — defeats the purpose of a single local MCP endpoint and pushes server selection to every client.
- **Transparent passthrough only** — cannot aggregate tools, enforce per-tool ACLs, or record a unified invocation log.
- **Full OpenAPI 3.1/serialization edge-case parity in v0.1** — a large schema/operation-mapping surface; Octra implements a bounded JSON/YAML subset with external refs.
- **Kong or an external MCP proxy** — adds a service dependency and a control plane that contradicts local-first installation.
- **No ACLs / open local access only** — leaves no path for multiple local consumers or agents with different tool permissions.

## Consequences

**Easier / gained:**

- One `/mcp` endpoint works for clients that support Streamable HTTP.
- stdio and HTTP upstreams share the same discovery, ACL, and audit model.
- Tool names are stable and collision-free across servers.
- Every call, denial, and failure is observable in the local database.

**Harder / accepted trade-offs:**

- The tool namespace limits server and tool names (the separator is reserved) and requires validation on discovery.
- A session is anchored to the first registered server because `mcp_sessions.server_id` is non-null; a gateway session can span servers but the schema cannot yet express that cleanly.
- Notifications are live-only; a client that connects after a notification misses it, and reloads stop existing streams from receiving notifications until reconnect.
- CEL expressions use the cel-interpreter built-ins; Kong-specific extensions and request headers/body are not exposed. Expressions are recompiled per evaluation.
- OIDC discovery and introspection caches are in-process; introspection validates `active`/`exp`/`aud`/scope but not `iss`/`nbf`/`iat`, and there is no auto-provisioning of consumer rows. Group claims map only to existing consumer groups by name.
- The gateway exposes one global `/mcp` endpoint plus scoped `/mcp/<name|route_path>` endpoints; listener `sources` filter the catalog.
- stdio child processes are a local code-execution boundary; operators must trust the commands they register.

**Follow-ups:**

- Add private_key_jwt/mTLS client authentication for introspection if a deployment needs it.
- Add a session model that does not require a server anchor.
- Add resource/prompt subscriptions, notification replay, and stdio server-initiated request handling when clients need them.
- Add a reference test that installs a stdio server and an HTTP server and exercises aggregation, ACL denial, and audit rows.

## Verification

**Implementation impact:** `crates/octra-mcp-core/src/`, `crates/octra-mcp-gateway/src/http.rs`, `crates/octra-mcp-gateway/src/stdio.rs`, `crates/octra-mcp-gateway/src/servers.rs`, `crates/octra-mcp-gateway/src/data.rs`, `crates/octra-mcp-gateway/src/auth.rs`, `crates/octra-mcp-gateway/src/control.rs`, `migrations/0004_mcp_gateway.sql`, `migrations/0009_gateway_entities.sql`.

**Verification criteria:**

- `initialize` returns a negotiated protocol version and an `Mcp-Session-Id`.
- Every later request without a valid session header is rejected.
- `tools/list` returns only enabled, ACL-allowed tools with `<server>__<tool>` names.
- `tools/call` routes to the correct upstream and records an invocation row.
- An ACL denial records a denied invocation and returns a JSON-RPC forbidden error.
- A failed connection is retried once after the server is restarted.
- DELETE terminates the session; a later request with the same session fails.
- `cargo test -p octra-mcp-gateway -p octra-mcp-core` passes.

# References

[1] Kong, "AI MCP Proxy plugin." https://developer.konghq.com/plugins/ai-mcp-proxy/
[2] Kong, "Aggregate MCP tools from multiple AI MCP Proxy plugins." https://developer.konghq.com/ai-gateway/v1/mcp/aggregate-mcp-tools/
[3] Kong, "AI Gateway 2.x concepts." https://developer.konghq.com/ai-gateway/ai-gateway-v2-concepts/
[4] Model Context Protocol, "Specification 2025-06-18." https://modelcontextprotocol.io/specification/2025-06-18
[5] Octra repository, `crates/octra-mcp-*`. https://github.com/luozhouyang/octra
[6] Model Context Protocol, "Specification 2025-11-25." https://modelcontextprotocol.io/specification/2025-11-25

## Amendment

2026-11-09: The Context paragraph that says Octra does not convert arbitrary REST APIs into MCP tools is superseded by this record's Decision and the implementation. The gateway supports `conversion-listener` and `conversion-only` servers that generate HTTP tools from inline or fetched OpenAPI 3.x JSON/YAML, including local `document_base_dir` references confined to that root. The aggregator, session, ACL, OIDC, stdio, notification, and audit decisions in this record are unchanged.

2026-12-05: The conversion path normalizes OpenAPI 3.1-only schema constructs (type arrays, numeric `exclusiveMinimum`/`exclusiveMaximum`, `const`, schema-level `examples`, `contentMediaType`/`contentEncoding`, and boolean schemas) into the closest 3.0 shape before `openapiv3` deserialization, resolves local `components.pathItems` references, preserves the full RFC 6570 reserved set for `allowReserved`, and serializes `deepObject` parameters recursively with a bounded depth. `webhooks`, `$ref` sibling semantics, union behavior beyond the first non-null type, and recursive or cyclic external schemas remain out of scope.

2026-12-05: The negotiated MCP protocol window now includes `2025-11-25` as the latest revision, followed by `2025-06-18`, `2025-03-26`, and `2024-11-05`. The gateway does not advertise the experimental tasks capability or implement task RPCs; clients that do not negotiate that capability continue to use ordinary tool calls. Invalid or unsupported `MCP-Protocol-Version` headers now return HTTP 400, as the transport requires.
