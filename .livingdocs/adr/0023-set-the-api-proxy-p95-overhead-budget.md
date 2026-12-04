---
type: ADR
title: Set the API proxy p95 overhead budget
description: Define a release-mode loopback benchmark and a p95 overhead budget for the API proxy.
owner: luozhouyang
status: Accepted
timestamp: 2026-12-04T16:54:27Z
---

# 0023. Set the API proxy p95 overhead budget

## Context

The PRD R2 claims the API gateway proxies requests with low overhead but does not define a budget or a benchmark. Existing tests assert routing, authentication, plugins, retries, and streaming; none measures latency. A performance claim without a reproducible benchmark is unfalsifiable, and a hot-path regression can land without notice.

## Decision

Define one release-mode loopback benchmark and a p95 overhead budget.

- **Benchmark:** `crates/api_gateway/octra-api-gateway/tests/proxy_overhead.rs`, run by `scripts/bench-proxy.sh` with `cargo test --release`.
- **Workload:** 50 warmup requests and 500 measured sequential `GET /bench` requests over HTTP/1.1 keep-alive. The upstream returns a fixed 1 KiB JSON body. Direct and proxied clients use the same pool and timeout settings.
- **Metric:** p95 of the gateway end-to-end latency minus p95 of the direct-upstream latency. The benchmark also prints p50 and p99 for both.
- **Budget:** p95 overhead must be at most **5 ms** on the reference machine. The test fails when the budget is exceeded.
- **Baseline:** on 2026-12-05, Apple Silicon (local developer machine), the first release run measured direct p50/p95/p99 = 0.172/0.273/0.356 ms, proxied = 0.848/1.224/2.612 ms, overhead = 0.676/0.951/2.256 ms. The 5 ms budget leaves headroom for shared-runner noise while still catching order-of-magnitude regressions.
- **Scope:** this budget covers the HTTP/1.1 loopback proxy path with no plugins, TLS, or concurrency. TLS, WAN latency, plugin-heavy chains, throughput, and tail latency under load need separate benchmarks.
- **Enforcement:** CI does not run the benchmark because shared-runner timing is noisy. Run the script before publishing a performance claim or changing the proxy hot path. A dedicated performance runner can gate it later.

## Consequences

Easier:

- The performance claim has a concrete, reproducible definition.
- A regression above 5 ms fails one command.
- The benchmark stays out of the default test suite, so `cargo test` remains fast and deterministic.

Harder:

- The budget is machine-sensitive; the reference baseline must be refreshed when the hardware or toolchain changes.
- The benchmark does not cover TLS, concurrency, throughput, or plugin-heavy chains.

## Verification

- `bash scripts/bench-proxy.sh` builds the release test, runs 500 measured requests, prints p50/p95/p99, and exits 0 only when p95 overhead is at most 5 ms.
- The test is `#[ignore]`d, so the default workspace run does not execute it.
- Run the benchmark on the reference machine and update the baseline in this record when the budget or hardware changes.

## References

- [PRD 0001 R2](../prd/0001-local-first-unified-gateway-v0-1.md)
- [ADR 0001 — Use Axum and reqwest for the data plane](0001-use-axum-and-reqwest-for-the-data-plane.md)
- `crates/api_gateway/octra-api-gateway/tests/proxy_overhead.rs`
- `scripts/bench-proxy.sh`
