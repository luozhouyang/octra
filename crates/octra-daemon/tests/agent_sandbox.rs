//! Sandbox mode must never read or write the real agent configuration files.

use std::fs;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use octra_agent_core::{AgentContext, AgentControlState, AgentRegistry, control_router};
use octra_config::OctraConfig;
use octra_storage::Storage;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn body_json(response: Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn request(method: &str, uri: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    builder
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
        .unwrap()
}

fn write_fake_binary(dir: &std::path::Path, name: &str) {
    let path = dir.join(name);
    fs::write(&path, "#!/bin/sh\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[tokio::test]
async fn sandbox_mode_keeps_writes_under_the_sandbox_home() {
    let home = tempfile::tempdir().unwrap();
    let binaries = tempfile::tempdir().unwrap();
    let claude = binaries.path().join("claude");
    fs::write(&claude, "#!/bin/sh\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut config = OctraConfig::default();
    config.agents.sandbox_home = Some(home.path().display().to_string());
    config.agents.sandbox_path = Some(binaries.path().display().to_string());

    let storage = Arc::new(Storage::connect_in_memory().await.unwrap());
    let app = control_router(AgentControlState::new(storage, Arc::new(config)));

    let mode = body_json(
        app.clone()
            .oneshot(request("GET", "/api/v1/agents/mode", None))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(mode["sandbox"], true);
    assert_eq!(mode["home"], home.path().display().to_string());

    let agents = body_json(
        app.clone()
            .oneshot(request("GET", "/api/v1/agents", None))
            .await
            .unwrap(),
    )
    .await;
    let claude = agents
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == "claude-code")
        .unwrap();
    assert_eq!(claude["detection"]["installed"], true);
    assert_eq!(claude["config"]["exists"], false);

    let applied = body_json(
        app.clone()
            .oneshot(request(
                "POST",
                "/api/v1/agents/claude-code/apply",
                Some(json!({
                    "base_url": "http://127.0.0.1:8080",
                    "virtual_model_id": "octra-default",
                    "virtual_key": "octra-abcdefghijklmnop"
                })),
            ))
            .await
            .unwrap(),
    )
    .await;

    let path = applied["path"].as_str().unwrap();
    assert!(path.starts_with(home.path().to_str().unwrap()));
    let settings = home.path().join(".claude/settings.json");
    assert!(settings.is_file());
    let content = fs::read_to_string(&settings).unwrap();
    assert!(content.contains("http://127.0.0.1:8080"));
    assert!(content.contains("octra-abcdefghijklmnop"));

    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/agents/claude-code/restore",
            Some(json!({})),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!settings.exists());
}

#[tokio::test]
async fn sandbox_apply_restore_round_trips_all_agents() {
    let home = tempfile::tempdir().unwrap();
    let binaries = tempfile::tempdir().unwrap();
    for binary in ["claude", "codex", "opencode", "cn", "cline"] {
        write_fake_binary(binaries.path(), binary);
    }

    let mut config = OctraConfig::default();
    config.agents.sandbox_home = Some(home.path().display().to_string());
    config.agents.sandbox_path = Some(binaries.path().display().to_string());

    let storage = Arc::new(Storage::connect_in_memory().await.unwrap());
    let app = control_router(AgentControlState::new(storage, Arc::new(config)));
    let context = AgentContext::for_home(home.path());
    let registry = AgentRegistry::builtin();

    let cases = [
        (
            "claude-code",
            r#"{
  "env": {"KEEP_ME": "1"},
  "permissions": {"allow": ["Bash"]}
}"#,
        ),
        (
            "codex",
            r#"# personal config
model = "gpt-5"
model_provider = "openai"

[model_providers.openai]
name = "OpenAI"
base_url = "https://api.openai.com/v1"
"#,
        ),
        (
            "opencode",
            r#"{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "anthropic": {"npm": "@ai-sdk/anthropic", "name": "Anthropic"}
  }
}"#,
        ),
        (
            "continue",
            r#"name: Personal
version: 1.0.0
schema: v1
models:
  - name: gpt-4o
    provider: openai
    model: gpt-4o
    apiBase: https://api.openai.com/v1
rules:
  - Be concise
"#,
        ),
        (
            "cline",
            r#"{
  "version": 1,
  "lastUsedProvider": "cline",
  "modes": {},
  "providers": {
    "cline": {
      "settings": {"provider": "cline", "model": "anthropic/claude-sonnet-4.6"},
      "updatedAt": "2026-01-01T00:00:00.000Z",
      "tokenSource": "oauth"
    }
  }
}"#,
        ),
    ];

    for (id, initial) in cases {
        let adapter = registry.get(id).expect("registered adapter");
        let path = adapter.config_path(&context);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, initial).unwrap();
        let original = fs::read(&path).unwrap();

        let applied = body_json(
            app.clone()
                .oneshot(request(
                    "POST",
                    &format!("/api/v1/agents/{id}/apply"),
                    Some(json!({
                        "base_url": "http://127.0.0.1:8080",
                        "virtual_model_id": "octra-default",
                        "virtual_key": "octra-abcdefghijklmnop"
                    })),
                ))
                .await
                .unwrap(),
        )
        .await;

        assert_eq!(
            applied["path"].as_str().unwrap(),
            path.display().to_string(),
            "{id}"
        );
        let applied_content = fs::read_to_string(&path).unwrap();
        assert_ne!(applied_content.as_bytes(), original.as_slice(), "{id}");
        assert!(applied_content.contains("http://127.0.0.1:8080"), "{id}");
        assert!(applied_content.contains("octra-abcdefghijklmnop"), "{id}");

        let restored = body_json(
            app.clone()
                .oneshot(request(
                    "POST",
                    &format!("/api/v1/agents/{id}/restore"),
                    Some(json!({})),
                ))
                .await
                .unwrap(),
        )
        .await;

        assert_eq!(restored["removed"].as_bool(), Some(false), "{id}");
        assert_eq!(fs::read(&path).unwrap(), original, "{id}");
    }
}
