//! Cline CLI adapter (`~/.cline/data/settings/providers.json`).
//!
//! Cline keeps provider credentials in one JSON document. Octra updates the
//! `openai-compatible` entry, leaving the active mode, every other provider,
//! and unknown app-managed fields in place.

use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::AgentError;
use crate::adapter::{
    AgentAdapter, AgentContext, ApplyProfile, ConfigChange, ConfigField, ConfigView,
    RenderedConfig, base_url_for, mask_secret, same_base_url,
};

pub const PROVIDER_ID: &str = "openai-compatible";
const FILE_VERSION: u64 = 1;

#[derive(Debug, Default)]
pub struct ClineAdapter;

impl AgentAdapter for ClineAdapter {
    fn id(&self) -> &'static str {
        "cline"
    }

    fn name(&self) -> &'static str {
        "Cline"
    }

    fn vendor(&self) -> &'static str {
        "Cline"
    }

    fn binary(&self) -> &'static str {
        "cline"
    }

    fn config_path(&self, ctx: &AgentContext) -> PathBuf {
        ctx.home
            .join(".cline")
            .join("data")
            .join("settings")
            .join("providers.json")
    }

    fn matches_base_url(&self, value: &str, expected: &str) -> bool {
        same_base_url(value, expected) || same_base_url(value, &base_url_for(expected, "/v1"))
    }

    fn read(&self, content: &str, path: &Path) -> Result<ConfigView, AgentError> {
        let root = parse_document(content, path)?;
        let providers = root.get("providers").and_then(Value::as_object);
        let entry = match providers.and_then(|providers| providers.get(PROVIDER_ID)) {
            Some(entry) => {
                let entry = entry.as_object().ok_or_else(|| {
                    invalid(path, "`providers.openai-compatible` must be an object")
                })?;
                let settings = entry
                    .get("settings")
                    .ok_or_else(|| {
                        invalid(path, "`providers.openai-compatible.settings` is missing")
                    })?
                    .as_object()
                    .ok_or_else(|| {
                        invalid(
                            path,
                            "`providers.openai-compatible.settings` must be an object",
                        )
                    })?;
                Some(settings)
            }
            None => None,
        };

        let base_url = entry.and_then(|settings| string(settings, "baseUrl"));
        let model = entry.and_then(|settings| string(settings, "model"));
        let api_key = entry.and_then(|settings| string(settings, "apiKey"));

        let mut fields = Vec::new();
        if let Some(last_used) = root.get("lastUsedProvider").and_then(Value::as_str) {
            fields.push(ConfigField {
                key: "lastUsedProvider".to_string(),
                value: Some(last_used.to_string()),
                masked: false,
            });
        }
        if let Some(settings) = entry {
            for key in ["baseUrl", "model", "provider", "protocol", "client"] {
                fields.push(ConfigField {
                    key: format!("providers.{PROVIDER_ID}.settings.{key}"),
                    value: string(settings, key).map(str::to_string),
                    masked: false,
                });
            }
            if let Some(api_key) = api_key {
                fields.push(ConfigField {
                    key: format!("providers.{PROVIDER_ID}.settings.apiKey"),
                    value: Some(mask_secret(api_key)),
                    masked: true,
                });
            }
        }

        let mut warnings = Vec::new();
        if let Some(providers) = providers {
            let mut others: Vec<&str> = providers
                .keys()
                .map(String::as_str)
                .filter(|id| *id != PROVIDER_ID)
                .collect();
            if !others.is_empty() {
                others.sort_unstable();
                warnings.push(format!(
                    "the file also configures other providers ({}); applying keeps them unchanged",
                    others.join(", ")
                ));
            }
        }
        if let Some(last_used) = root.get("lastUsedProvider").and_then(Value::as_str)
            && last_used != PROVIDER_ID
        {
            warnings.push(format!(
                "the active provider is '{last_used}', not '{PROVIDER_ID}'"
            ));
        }

        Ok(ConfigView {
            path: path.display().to_string(),
            exists: true,
            base_url: base_url.map(str::to_string),
            model: model.map(str::to_string),
            provider_configured: entry.is_some(),
            fields,
            warnings,
        })
    }

    fn render(
        &self,
        current: Option<&str>,
        path: &Path,
        profile: &ApplyProfile,
    ) -> Result<RenderedConfig, AgentError> {
        let mut root = match current {
            Some(content) => Value::Object(parse_document(content, path)?),
            None => json!({ "version": FILE_VERSION, "modes": {} }),
        };
        let object = root.as_object_mut().expect("object was constructed above");
        let mut changes = Vec::new();

        if !object.contains_key("version") {
            object.insert("version".to_string(), json!(FILE_VERSION));
        }
        if !object.contains_key("modes") {
            object.insert("modes".to_string(), json!({}));
        }

        let previous_last_used = object
            .get("lastUsedProvider")
            .and_then(Value::as_str)
            .map(str::to_string);
        if previous_last_used.as_deref() != Some(PROVIDER_ID) {
            changes.push(ConfigChange {
                field: "lastUsedProvider".to_string(),
                before: previous_last_used,
                after: Some(PROVIDER_ID.to_string()),
            });
        }
        object.insert("lastUsedProvider".to_string(), json!(PROVIDER_ID));

        let providers = ensure_object(object, "providers", path)?;
        let entry = ensure_object(providers, PROVIDER_ID, path)?;
        let settings = ensure_object(entry, "settings", path)?;

        set_string(
            settings,
            "provider",
            PROVIDER_ID,
            field("provider"),
            &mut changes,
        );
        set_string(
            settings,
            "apiKey",
            &profile.virtual_key,
            field("apiKey"),
            &mut changes,
        );
        set_string(
            settings,
            "model",
            &profile.virtual_model_id,
            field("model"),
            &mut changes,
        );
        set_string(
            settings,
            "baseUrl",
            &base_url_for(&profile.base_url, "/v1"),
            field("baseUrl"),
            &mut changes,
        );
        set_string(
            settings,
            "protocol",
            "openai-chat",
            field("protocol"),
            &mut changes,
        );
        set_string(
            settings,
            "client",
            PROVIDER_ID,
            field("client"),
            &mut changes,
        );

        entry.insert(
            "updatedAt".to_string(),
            json!(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
        );
        entry.insert("tokenSource".to_string(), json!("manual"));

        let content = serde_json::to_string_pretty(&root)
            .map_err(|error| AgentError::InvalidConfig(format!("cannot encode config: {error}")))?;

        Ok(RenderedConfig {
            content: format!("{content}\n"),
            changes,
            warnings: Vec::new(),
        })
    }
}

fn field(key: &str) -> String {
    format!("providers.{PROVIDER_ID}.settings.{key}")
}

fn parse_document(content: &str, path: &Path) -> Result<Map<String, Value>, AgentError> {
    let value: Value = serde_json::from_str(content)
        .map_err(|error| invalid(path, &format!("is not valid JSON: {error}")))?;
    let object = value
        .as_object()
        .cloned()
        .ok_or_else(|| invalid(path, "must contain a JSON object"))?;

    match object.get("version") {
        Some(Value::Number(version)) if version.as_u64() == Some(FILE_VERSION) => {}
        Some(_) => {
            return Err(invalid(
                path,
                &format!("has an unsupported `version`; expected {FILE_VERSION}"),
            ));
        }
        None => {
            return Err(invalid(
                path,
                &format!("is missing `version: {FILE_VERSION}`"),
            ));
        }
    }
    for key in ["providers", "modes"] {
        if object.get(key).is_some_and(|value| !value.is_object()) {
            return Err(invalid(path, &format!("`{key}` must be an object")));
        }
    }
    if object
        .get("lastUsedProvider")
        .is_some_and(|value| !value.is_string())
    {
        return Err(invalid(path, "`lastUsedProvider` must be a string"));
    }
    Ok(object)
}

fn ensure_object<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
    path: &Path,
) -> Result<&'a mut Map<String, Value>, AgentError> {
    parent
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            AgentError::InvalidConfig(format!("{}: `{key}` must be an object", path.display()))
        })
}

fn string<'a>(mapping: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    mapping.get(key).and_then(Value::as_str)
}

fn set_string(
    mapping: &mut Map<String, Value>,
    key: &str,
    value: &str,
    field: String,
    changes: &mut Vec<ConfigChange>,
) {
    let before = string(mapping, key).map(str::to_string);
    let secret = key == "apiKey";
    if before.as_deref() != Some(value) {
        changes.push(ConfigChange {
            field,
            before: before.map(|before| if secret { mask_secret(&before) } else { before }),
            after: Some(if secret {
                mask_secret(value)
            } else {
                value.to_string()
            }),
        });
    }
    mapping.insert(key.to_string(), json!(value));
}

fn invalid(path: &Path, message: &str) -> AgentError {
    AgentError::InvalidConfig(format!("{} {message}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::ClineAdapter;
    use crate::adapter::{AgentAdapter, ApplyProfile};

    fn profile() -> ApplyProfile {
        ApplyProfile {
            base_url: "http://127.0.0.1:8080".to_string(),
            virtual_model_id: "octra-default".to_string(),
            virtual_key: "octra-abcdefghijklmnop".to_string(),
        }
    }

    fn settings() -> &'static str {
        r#"{
  "version": 1,
  "lastUsedProvider": "cline",
  "modes": {"voiceInput": {"providerId": "openai", "modelId": "whisper"}},
  "repairs": {"bedrockProfile": true},
  "providers": {
    "cline": {
      "settings": {"provider": "cline", "model": "anthropic/claude-sonnet-4.6"},
      "updatedAt": "2026-01-01T00:00:00.000Z",
      "tokenSource": "oauth"
    },
    "openai-compatible": {
      "settings": {
        "provider": "openai-compatible",
        "apiKey": "octra-abcdefghijklmnop",
        "model": "octra-default",
        "baseUrl": "http://127.0.0.1:8080/v1",
        "protocol": "openai-chat",
        "client": "openai-compatible",
        "headers": {"X-Keep": "1"}
      },
      "updatedAt": "2026-01-01T00:00:00.000Z",
      "tokenSource": "manual"
    }
  }
}"#
    }

    #[test]
    fn reads_and_masks_an_existing_key() {
        let view = ClineAdapter
            .read(settings(), Path::new("/tmp/providers.json"))
            .unwrap();

        assert_eq!(view.base_url.as_deref(), Some("http://127.0.0.1:8080/v1"));
        assert_eq!(view.model.as_deref(), Some("octra-default"));
        assert!(view.provider_configured);
        let api_key = view
            .fields
            .iter()
            .find(|field| field.key.ends_with(".apiKey"))
            .unwrap();
        assert!(api_key.masked);
        assert!(
            !api_key
                .value
                .as_deref()
                .unwrap()
                .contains("abcdefghijklmnop")
        );
        assert!(
            view.warnings
                .iter()
                .any(|warning| warning.contains("other providers"))
        );
    }

    #[test]
    fn render_preserves_other_providers_and_top_level_fields() {
        let rendered = ClineAdapter
            .render(
                Some(settings()),
                Path::new("/tmp/providers.json"),
                &profile(),
            )
            .unwrap();
        let root: serde_json::Value = serde_json::from_str(&rendered.content).unwrap();

        assert_eq!(root["version"], 1);
        assert_eq!(root["lastUsedProvider"], "openai-compatible");
        assert_eq!(root["modes"]["voiceInput"]["modelId"], "whisper");
        assert_eq!(root["repairs"]["bedrockProfile"], true);
        assert_eq!(
            root["providers"]["cline"]["settings"]["model"],
            "anthropic/claude-sonnet-4.6"
        );
        assert_eq!(
            root["providers"]["openai-compatible"]["settings"]["headers"]["X-Keep"],
            "1"
        );
        assert_eq!(
            root["providers"]["openai-compatible"]["settings"]["baseUrl"],
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            root["providers"]["openai-compatible"]["settings"]["protocol"],
            "openai-chat"
        );
        assert_eq!(
            root["providers"]["openai-compatible"]["tokenSource"],
            "manual"
        );
        assert!(root["providers"]["openai-compatible"]["updatedAt"].is_string());
        assert!(!rendered.changes.iter().any(|change| {
            change
                .after
                .as_deref()
                .is_some_and(|value| value.contains("abcdefghijklmnop"))
        }));
    }

    #[test]
    fn creates_the_file_when_missing() {
        let rendered = ClineAdapter
            .render(None, Path::new("/tmp/providers.json"), &profile())
            .unwrap();
        let root: serde_json::Value = serde_json::from_str(&rendered.content).unwrap();

        assert_eq!(root["version"], 1);
        assert_eq!(root["modes"], serde_json::json!({}));
        assert_eq!(root["lastUsedProvider"], "openai-compatible");
        assert_eq!(
            root["providers"]["openai-compatible"]["settings"]["model"],
            "octra-default"
        );
    }

    #[test]
    fn rejects_unsupported_versions_and_non_objects() {
        let error = ClineAdapter
            .read(
                r#"{"version": 2, "providers": {}}"#,
                Path::new("/tmp/providers.json"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("unsupported `version`"));

        let error = ClineAdapter
            .read("[]", Path::new("/tmp/providers.json"))
            .unwrap_err();
        assert!(error.to_string().contains("JSON object"));

        let error = ClineAdapter
            .read(
                r#"{"version": 1, "providers": []}"#,
                Path::new("/tmp/providers.json"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("`providers` must be an object"));
    }

    #[test]
    fn treats_the_v1_prefix_as_the_same_gateway() {
        assert!(ClineAdapter.matches_base_url("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080"));
        assert!(ClineAdapter.matches_base_url("http://127.0.0.1:8080", "http://127.0.0.1:8080"));
        assert!(
            !ClineAdapter.matches_base_url("http://127.0.0.1:8080/v2", "http://127.0.0.1:8080")
        );
    }
}
