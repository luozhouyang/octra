//! Release-mode API proxy overhead benchmark.
//!
//! This test is ignored by default so the workspace test suite stays fast and
//! deterministic. Run it with `bash scripts/bench-proxy.sh`; the test fails
//! when the p95 gateway overhead exceeds the budget recorded in ADR 0023.

mod common;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{StatusCode, header};
use axum::routing::get;
use common::{gateway, seed_service};
use reqwest::Client;

const WARMUP_REQUESTS: usize = 50;
const MEASURED_REQUESTS: usize = 500;
const RESPONSE_BYTES: usize = 1024;
const P95_OVERHEAD_BUDGET_MS: f64 = 5.0;

struct BenchUpstream {
    addr: SocketAddr,
}

async fn spawn_bench_upstream() -> BenchUpstream {
    let payload = format!(
        r#"{{"ok":true,"payload":"{}"}}"#,
        "x".repeat(RESPONSE_BYTES)
    );
    let app = Router::new().route(
        "/bench",
        get(move || {
            let payload = payload.clone();
            async move {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    payload,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    BenchUpstream { addr }
}

fn percentile(samples: &[Duration], percentile: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let index = ((sorted.len() as f64 * percentile).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len().saturating_sub(1));
    sorted[index].as_secs_f64() * 1_000.0
}

async fn measure(client: &Client, url: &str, requests: usize) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(requests);
    for _ in 0..requests {
        let started = Instant::now();
        let response = client.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.bytes().await.unwrap();
        assert!(!body.is_empty());
        samples.push(started.elapsed());
    }
    samples
}

async fn warm_up(client: &Client, url: &str) {
    for _ in 0..WARMUP_REQUESTS {
        let response = client.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.bytes().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release-mode performance benchmark; run scripts/bench-proxy.sh"]
async fn p95_proxy_overhead_stays_within_budget() {
    let upstream = spawn_bench_upstream().await;
    let gateway = gateway().await;
    seed_service(
        &gateway.storage,
        "svc-bench",
        &format!("http://{}", upstream.addr),
        false,
        "/bench",
        false,
    )
    .await;
    gateway.reload().await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = listener.local_addr().unwrap();
    let router = gateway.router.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let direct = Client::builder().pool_max_idle_per_host(1).build().unwrap();
    let proxied = Client::builder().pool_max_idle_per_host(1).build().unwrap();
    let direct_url = format!("http://{}/bench", upstream.addr);
    let gateway_url = format!("http://{}/bench", gateway_addr);

    warm_up(&direct, &direct_url).await;
    warm_up(&proxied, &gateway_url).await;

    let direct_samples = measure(&direct, &direct_url, MEASURED_REQUESTS).await;
    let proxied_samples = measure(&proxied, &gateway_url, MEASURED_REQUESTS).await;

    let direct_p50 = percentile(&direct_samples, 0.50);
    let direct_p95 = percentile(&direct_samples, 0.95);
    let direct_p99 = percentile(&direct_samples, 0.99);
    let proxied_p50 = percentile(&proxied_samples, 0.50);
    let proxied_p95 = percentile(&proxied_samples, 0.95);
    let proxied_p99 = percentile(&proxied_samples, 0.99);
    let overhead_p50 = proxied_p50 - direct_p50;
    let overhead_p95 = proxied_p95 - direct_p95;
    let overhead_p99 = proxied_p99 - direct_p99;

    println!("direct   p50={direct_p50:.3}ms p95={direct_p95:.3}ms p99={direct_p99:.3}ms");
    println!("proxied  p50={proxied_p50:.3}ms p95={proxied_p95:.3}ms p99={proxied_p99:.3}ms");
    println!("overhead p50={overhead_p50:.3}ms p95={overhead_p95:.3}ms p99={overhead_p99:.3}ms");

    assert!(
        overhead_p95 <= P95_OVERHEAD_BUDGET_MS,
        "p95 overhead {overhead_p95:.3}ms exceeds the {P95_OVERHEAD_BUDGET_MS:.3}ms budget"
    );
}
