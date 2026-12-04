//! Continue adapter (`~/.continue/config.yaml`).
//!
//! Continue keeps models, rules, prompts and MCP servers in one YAML file.
//! Octra writes a single OpenAI-compatible model entry and leaves every other
//! top-level key untouched. The merge round-trips through a YAML value tree, so
//! comments cannot survive a rewrite.

use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};

use crate::AgentError;
use crate::adapter::{
    AgentAdapter, AgentContext, ApplyProfile, ConfigChange, ConfigField, ConfigView,
    RenderedConfig, base_url_for, mask_secret, same_base_url,
};

pub const PROVIDER_ID: &str = "openai";

const CONFIG_NAME: &str = "Octra";
const CONFIG_VERSION: &str = "1.0.0";
const SCHEMA_VERSION: &str = "v1";
const ROLES: [&str; 3] = ["chat", "edit", "apply"];
/// Octra virtual keys carry this prefix, which makes the managed model entry
/// identifiable even though Continue has no provider IDs of its own.
const VIRTUAL_KEY_PREFIX: &str = "octra-";

#[derive(Debug, Default)]
pub struct ContinueAdapter;

impl AgentAdapter for ContinueAdapter {
    fn id(&self) -> &'static str {
        "continue"
    }

    fn name(&self) -> &'static str {
        "Continue"
    }

    fn vendor(&self) -> &'static str {
        "Continue"
    }

    fn binary(&self) -> &'static str {
        "cn"
    }

    fn config_path(&self, ctx: &AgentContext) -> PathBuf {
        ctx.home.join(".continue").join("config.yaml")
    }

    fn matches_base_url(&self, value: &str, expected: &str) -> bool {
        same_base_url(value, expected) || same_base_url(value, &base_url_for(expected, "/v1"))
    }

    fn read(&self, content: &str, path: &Path) -> Result<ConfigView, AgentError> {
        let root = parse_mapping(content, path)?;
        let models = match root.get("models") {
            Some(Value::Sequence(models)) => models.as_slice(),
            Some(_) => return Err(invalid(path, "`models` must be a list")),
            None => &[],
        };
        let entry = find_model(models, path)?;

        let base_url = entry.and_then(|entry| string(entry, "apiBase"));
        let model = entry.and_then(|entry| string(entry, "model"));
        let api_key = entry.and_then(|entry| string(entry, "apiKey"));

        let mut fields = Vec::new();
        if let Some(entry) = entry {
            for key in ["apiBase", "model", "name", "provider"] {
                fields.push(ConfigField {
                    key: format!("models[].{key}"),
                    value: string(entry, key).map(str::to_string),
                    masked: false,
                });
            }
            if let Some(roles) = roles_string(entry) {
                fields.push(ConfigField {
                    key: "models[].roles".to_string(),
                    value: Some(roles),
                    masked: false,
                });
            }
            if let Some(api_key) = api_key {
                fields.push(ConfigField {
                    key: "models[].apiKey".to_string(),
                    value: Some(mask_secret(api_key)),
                    masked: true,
                });
            }
        }

        let mut warnings = Vec::new();
        if entry.is_some() && base_url.is_some() && api_key.is_none() {
            warnings.push(
                "the Octra model entry has no apiKey; the gateway requires a virtual key once anonymous access is closed"
                    .to_string(),
            );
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
            Some(content) => parse_mapping(content, path)?,
            None => Mapping::new(),
        };
        let had_comments = current.is_some_and(has_yaml_comments);
        let mut changes = Vec::new();

        for (key, value) in [
            ("name", CONFIG_NAME),
            ("version", CONFIG_VERSION),
            ("schema", SCHEMA_VERSION),
        ] {
            if !root.contains_key(key) {
                root.insert(key_value(key), Value::String(value.to_string()));
            }
        }

        if !root.contains_key("models") {
            root.insert(key_value("models"), Value::Sequence(Vec::new()));
        }
        let models = root
            .get_mut("models")
            .and_then(Value::as_sequence_mut)
            .ok_or_else(|| invalid(path, "`models` must be a list"))?;

        let index = match managed_model_index(models, &profile.virtual_model_id) {
            Some(index) => index,
            None => {
                models.push(Value::Mapping(Mapping::new()));
                models.len() - 1
            }
        };
        let entry = models[index]
            .as_mapping_mut()
            .expect("the index points at a mapping");

        set_string(
            entry,
            "name",
            &profile.virtual_model_id,
            "models[].name",
            &mut changes,
        );
        set_string(
            entry,
            "provider",
            PROVIDER_ID,
            "models[].provider",
            &mut changes,
        );
        set_string(
            entry,
            "model",
            &profile.virtual_model_id,
            "models[].model",
            &mut changes,
        );
        set_string(
            entry,
            "apiBase",
            &base_url_for(&profile.base_url, "/v1"),
            "models[].apiBase",
            &mut changes,
        );
        set_secret(
            entry,
            "apiKey",
            &profile.virtual_key,
            "models[].apiKey",
            &mut changes,
        );

        let merged_roles = ROLES.join(", ");
        let previous_roles = roles_string(entry);
        if previous_roles.as_deref() != Some(merged_roles.as_str()) {
            changes.push(ConfigChange {
                field: "models[].roles".to_string(),
                before: previous_roles,
                after: Some(merged_roles),
            });
        }
        entry.insert(
            key_value("roles"),
            Value::Sequence(
                ROLES
                    .iter()
                    .map(|role| Value::String((*role).to_string()))
                    .collect(),
            ),
        );

        let content = serde_yaml::to_string(&Value::Mapping(root))
            .map_err(|error| AgentError::InvalidConfig(format!("cannot encode config: {error}")))?;
        let content = if content.ends_with('\n') {
            content
        } else {
            format!("{content}\n")
        };

        Ok(RenderedConfig {
            content,
            changes,
            warnings: if had_comments {
                vec![
                    "YAML comments are not preserved; applying rewrites the file without them"
                        .to_string(),
                ]
            } else {
                Vec::new()
            },
        })
    }
}

/// Finds the model entry Octra manages.
///
/// Continue has no provider ID, so the entry is identified by its OpenAI
/// provider plus the Octra virtual-key prefix. Entries with the exact roles
/// Octra writes are the fallback when the key was removed or replaced.
fn find_model<'a>(models: &'a [Value], path: &Path) -> Result<Option<&'a Mapping>, AgentError> {
    let mut shaped = None;
    for (index, value) in models.iter().enumerate() {
        let Some(entry) = value.as_mapping() else {
            return Err(invalid(
                path,
                &format!("`models[{index}]` must be a mapping"),
            ));
        };
        if string(entry, "provider") != Some(PROVIDER_ID) {
            continue;
        }
        if string(entry, "apiKey").is_some_and(|key| key.starts_with(VIRTUAL_KEY_PREFIX)) {
            return Ok(Some(entry));
        }
        let name = string(entry, "name");
        if name.is_some() && name == string(entry, "model") && has_octra_roles(entry) {
            shaped = Some(entry);
        }
    }
    Ok(shaped)
}

fn managed_model_index(models: &[Value], model_id: &str) -> Option<usize> {
    let mut exact = None;
    for (index, value) in models.iter().enumerate() {
        let Some(entry) = value.as_mapping() else {
            continue;
        };
        if string(entry, "provider") != Some(PROVIDER_ID) {
            continue;
        }
        if string(entry, "apiKey").is_some_and(|key| key.starts_with(VIRTUAL_KEY_PREFIX)) {
            return Some(index);
        }
        if string(entry, "name") == Some(model_id) && string(entry, "model") == Some(model_id) {
            exact = Some(index);
        }
    }
    exact
}

fn has_octra_roles(mapping: &Mapping) -> bool {
    mapping
        .get("roles")
        .and_then(Value::as_sequence)
        .is_some_and(|roles| {
            roles.len() == ROLES.len()
                && roles
                    .iter()
                    .filter_map(Value::as_str)
                    .eq(ROLES.iter().copied())
        })
}

fn parse_mapping(content: &str, path: &Path) -> Result<Mapping, AgentError> {
    let value: Value = serde_yaml::from_str(content)
        .map_err(|error| invalid(path, &format!("is not valid YAML: {error}")))?;
    match value {
        Value::Mapping(mapping) => Ok(mapping),
        _ => Err(invalid(path, "must contain a YAML mapping")),
    }
}

fn invalid(path: &Path, message: &str) -> AgentError {
    AgentError::InvalidConfig(format!("{} {message}", path.display()))
}

fn key_value(key: &str) -> Value {
    Value::String(key.to_string())
}

fn string<'a>(mapping: &'a Mapping, key: &str) -> Option<&'a str> {
    mapping.get(key).and_then(Value::as_str)
}

fn roles_string(mapping: &Mapping) -> Option<String> {
    let roles = mapping.get("roles")?.as_sequence()?;
    Some(
        roles
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn set_string(
    mapping: &mut Mapping,
    key: &str,
    value: &str,
    field: &str,
    changes: &mut Vec<ConfigChange>,
) {
    let before = string(mapping, key).map(str::to_string);
    if before.as_deref() != Some(value) {
        changes.push(ConfigChange {
            field: field.to_string(),
            before,
            after: Some(value.to_string()),
        });
    }
    mapping.insert(key_value(key), Value::String(value.to_string()));
}

fn set_secret(
    mapping: &mut Mapping,
    key: &str,
    value: &str,
    field: &str,
    changes: &mut Vec<ConfigChange>,
) {
    let before = string(mapping, key).map(str::to_string);
    if before.as_deref() != Some(value) {
        changes.push(ConfigChange {
            field: field.to_string(),
            before: before.map(|before| mask_secret(&before)),
            after: Some(mask_secret(value)),
        });
    }
    mapping.insert(key_value(key), Value::String(value.to_string()));
}

/// Detects a YAML comment outside quoted scalars. The parser drops comments,
/// so the renderer checks the source document before merging it.
fn has_yaml_comments(content: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut after_whitespace = true;

    for character in content.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if character == '\'' {
                in_single = false;
            }
            continue;
        }

        match character {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' if after_whitespace => return true,
            '\n' => {
                after_whitespace = true;
                continue;
            }
            _ => {}
        }
        after_whitespace = character.is_whitespace();
    }
    false
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::ContinueAdapter;
    use crate::adapter::{AgentAdapter, ApplyProfile};

    fn profile() -> ApplyProfile {
        ApplyProfile {
            base_url: "http://127.0.0.1:8080/".to_string(),
            virtual_model_id: "octra-default".to_string(),
            virtual_key: "octra-abcdefghijklmnop".to_string(),
        }
    }

    #[test]
    fn reads_and_masks_an_existing_key() {
        let content = r#"name: Personal
version: 1.0.0
schema: v1
models:
  - name: octra-default
    provider: openai
    model: octra-default
    apiBase: http://127.0.0.1:8080/v1
    apiKey: octra-abcdefghijklmnop
    roles: [chat, edit, apply]
"#;

        let view = ContinueAdapter
            .read(content, Path::new("/tmp/config.yaml"))
            .unwrap();

        assert_eq!(view.base_url.as_deref(), Some("http://127.0.0.1:8080/v1"));
        assert_eq!(view.model.as_deref(), Some("octra-default"));
        assert!(view.provider_configured);
        let api_key = view
            .fields
            .iter()
            .find(|field| field.key == "models[].apiKey")
            .unwrap();
        assert!(api_key.masked);
        assert!(
            !api_key
                .value
                .as_deref()
                .unwrap()
                .contains("abcdefghijklmnop")
        );
    }

    #[test]
    fn render_preserves_unrelated_settings_and_other_models() {
        let existing = r#"name: Personal
version: 1.0.0
schema: v1
models:
  - name: gpt-4o
    provider: openai
    model: gpt-4o
    apiBase: https://api.openai.com/v1
    apiKey: sk-test
rules:
  - Be concise
context:
  - provider: file
"#;

        let rendered = ContinueAdapter
            .render(Some(existing), Path::new("/tmp/config.yaml"), &profile())
            .unwrap();
        let root: serde_yaml::Value = serde_yaml::from_str(&rendered.content).unwrap();
        let models = root.get("models").unwrap().as_sequence().unwrap();

        assert_eq!(root.get("name").unwrap().as_str(), Some("Personal"));
        assert_eq!(models[0].get("model").unwrap().as_str(), Some("gpt-4o"));
        assert_eq!(models[0].get("apiKey").unwrap().as_str(), Some("sk-test"));
        assert_eq!(root.get("rules").unwrap().as_sequence().unwrap().len(), 1);
        assert_eq!(models.len(), 2);
        assert_eq!(
            models[1].get("apiBase").unwrap().as_str(),
            Some("http://127.0.0.1:8080/v1")
        );
        assert_eq!(
            models[1].get("model").unwrap().as_str(),
            Some("octra-default")
        );
        assert_eq!(
            models[1].get("roles").unwrap().as_sequence().unwrap().len(),
            3
        );
        assert!(!rendered.changes.iter().any(|change| {
            change
                .after
                .as_deref()
                .is_some_and(|value| value.contains("abcdefghijklmnop"))
        }));
    }

    #[test]
    fn updates_the_existing_octra_entry_in_place() {
        let existing = r#"name: Octra
version: 1.0.0
schema: v1
models:
  - name: octra-old
    provider: openai
    model: octra-old
    apiBase: http://127.0.0.1:8080/v1
    apiKey: octra-oldoldoldold
"#;

        let rendered = ContinueAdapter
            .render(Some(existing), Path::new("/tmp/config.yaml"), &profile())
            .unwrap();
        let root: serde_yaml::Value = serde_yaml::from_str(&rendered.content).unwrap();
        let models = root.get("models").unwrap().as_sequence().unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0].get("model").unwrap().as_str(),
            Some("octra-default")
        );
    }

    #[test]
    fn updates_the_matching_model_even_without_an_octra_prefixed_key() {
        let existing = r#"name: Octra
version: 1.0.0
schema: v1
models:
  - name: octra-default
    provider: openai
    model: octra-default
    apiBase: http://127.0.0.1:8080/v1
    apiKey: custom-key
"#;

        let rendered = ContinueAdapter
            .render(Some(existing), Path::new("/tmp/config.yaml"), &profile())
            .unwrap();
        let root: serde_yaml::Value = serde_yaml::from_str(&rendered.content).unwrap();
        let models = root.get("models").unwrap().as_sequence().unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0].get("apiKey").unwrap().as_str(),
            Some("octra-abcdefghijklmnop")
        );
    }

    #[test]
    fn warns_when_comments_cannot_be_preserved() {
        let existing = "# keep this comment\nname: Personal\nversion: 1.0.0\nschema: v1\n";

        let rendered = ContinueAdapter
            .render(Some(existing), Path::new("/tmp/config.yaml"), &profile())
            .unwrap();

        assert!(!rendered.content.contains("# keep this comment"));
        assert!(
            rendered
                .warnings
                .iter()
                .any(|warning| warning.contains("comments"))
        );
    }

    #[test]
    fn rejects_invalid_yaml_and_non_mapping_documents() {
        let error = ContinueAdapter
            .read("models: [", Path::new("/tmp/config.yaml"))
            .unwrap_err();
        assert!(error.to_string().contains("not valid YAML"));

        let error = ContinueAdapter
            .read("- one\n- two\n", Path::new("/tmp/config.yaml"))
            .unwrap_err();
        assert!(error.to_string().contains("YAML mapping"));
    }

    #[test]
    fn rejects_models_that_are_not_a_list() {
        let error = ContinueAdapter
            .render(
                Some("name: Personal\nmodels: {}\n"),
                Path::new("/tmp/config.yaml"),
                &profile(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("`models` must be a list"));
    }

    #[test]
    fn treats_the_v1_prefix_as_the_same_gateway() {
        assert!(
            ContinueAdapter.matches_base_url("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080")
        );
        assert!(ContinueAdapter.matches_base_url("http://127.0.0.1:8080", "http://127.0.0.1:8080"));
        assert!(
            !ContinueAdapter.matches_base_url("http://127.0.0.1:8080/v2", "http://127.0.0.1:8080")
        );
    }
}
