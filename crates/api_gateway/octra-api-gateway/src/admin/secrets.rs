//! `/admin/secrets/rotate`, `/admin/secrets/retire`, and the retirement
//! preview.

use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{AdminError, AdminResult};
use crate::ApiControlState;

/// Request body for a master-key retirement.
#[derive(Debug, Deserialize)]
pub struct RetireSecretsRequest {
    /// Retirement is irreversible, so the caller must opt in explicitly.
    #[serde(default)]
    pub confirm: bool,
}

/// Rotates the master key and re-encrypts every stored secret. The control
/// bearer token is enforced by the daemon around the control router.
pub async fn rotate(State(state): State<ApiControlState>) -> AdminResult<Json<Value>> {
    let report = state.storage.rotate_secrets().await?;
    Ok(Json(json!({ "rotated": report.rotated })))
}

/// Reports which master keys a retirement pass would remove and keep without
/// changing the key set. The control bearer token is enforced by the daemon
/// around the control router.
pub async fn preview(State(state): State<ApiControlState>) -> AdminResult<Json<Value>> {
    let preview = state.storage.preview_secret_retirement().await?;
    Ok(Json(json!({
        "retired": preview.retired,
        "remaining": preview.remaining,
        "retired_key_ids": preview.retired_key_ids,
        "retained_key_ids": preview.retained_key_ids,
    })))
}

/// Retires master keys no longer referenced by any stored secret while
/// keeping the active key. The caller must send `{"confirm": true}` because
/// retirement cannot be undone. Every attempt is written to the audit log.
pub async fn retire(
    State(state): State<ApiControlState>,
    Json(request): Json<RetireSecretsRequest>,
) -> AdminResult<Json<Value>> {
    if !request.confirm {
        audit_retirement(
            &state,
            "control.secrets.retire.denied",
            json!({ "reason": "confirmation_required" }),
        )
        .await;
        return Err(AdminError::schema(
            "retirement requires explicit confirmation: send {\"confirm\": true}",
        ));
    }

    let report = state.storage.retire_secrets().await?;
    audit_retirement(
        &state,
        "control.secrets.retire",
        json!({ "retired": report.retired, "remaining": report.remaining }),
    )
    .await;
    Ok(Json(json!({
        "retired": report.retired,
        "remaining": report.remaining,
    })))
}

async fn audit_retirement(state: &ApiControlState, action: &str, detail: Value) {
    if let Err(error) = state
        .storage
        .logs
        .insert_audit_log(
            Some("admin"),
            action,
            Some("/admin/secrets/retire"),
            &detail,
        )
        .await
    {
        tracing::warn!(%error, "cannot persist the secret-retirement audit log");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use octra_runtime::GatewayRuntime;
    use octra_storage::Storage;

    use super::*;

    async fn state() -> (Arc<Storage>, ApiControlState) {
        let storage = Arc::new(Storage::connect_in_memory().await.unwrap());
        let runtime = Arc::new(GatewayRuntime::bootstrap(storage.clone()).await.unwrap());
        let state = ApiControlState::new(storage.clone(), runtime);
        (storage, state)
    }

    #[tokio::test]
    async fn retire_reports_the_retired_and_remaining_counts() {
        let (storage, state) = state().await;
        storage.rotate_secrets().await.unwrap();

        let Json(value) = retire(State(state), Json(RetireSecretsRequest { confirm: true }))
            .await
            .unwrap();
        assert_eq!(value["retired"], 1);
        assert_eq!(value["remaining"], 1);
    }

    #[tokio::test]
    async fn retire_is_idempotent() {
        let (_, state) = state().await;

        let Json(first) = retire(
            State(state.clone()),
            Json(RetireSecretsRequest { confirm: true }),
        )
        .await
        .unwrap();
        assert_eq!(first["retired"], 0);
        assert_eq!(first["remaining"], 1);
        let Json(second) = retire(State(state), Json(RetireSecretsRequest { confirm: true }))
            .await
            .unwrap();
        assert_eq!(second, first);
    }

    #[tokio::test]
    async fn preview_reports_without_retiring() {
        let (storage, state) = state().await;
        storage.rotate_secrets().await.unwrap();
        let before = storage.preview_secret_retirement().await.unwrap();
        assert_eq!(before.retired, 1);

        let Json(value) = preview(State(state)).await.unwrap();
        assert_eq!(value["retired"], 1);
        assert_eq!(value["remaining"], 1);
        assert_eq!(value["retired_key_ids"].as_array().unwrap().len(), 1);
        assert_eq!(value["retained_key_ids"].as_array().unwrap().len(), 1);
        assert_eq!(storage.preview_secret_retirement().await.unwrap(), before);
    }

    #[tokio::test]
    async fn retire_requires_confirmation_and_audits_the_denial() {
        let (storage, state) = state().await;
        storage.rotate_secrets().await.unwrap();

        let error = retire(State(state), Json(RetireSecretsRequest { confirm: false }))
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            storage.preview_secret_retirement().await.unwrap().retired,
            1
        );

        let logs = storage.logs.list_audit_logs(10).await.unwrap();
        assert!(logs.iter().any(|log| {
            log.action == "control.secrets.retire.denied"
                && log.detail["reason"] == "confirmation_required"
        }));
    }

    #[tokio::test]
    async fn successful_retirement_is_audited_with_counts() {
        let (storage, state) = state().await;
        storage.rotate_secrets().await.unwrap();

        let Json(_) = retire(State(state), Json(RetireSecretsRequest { confirm: true }))
            .await
            .unwrap();

        let logs = storage.logs.list_audit_logs(10).await.unwrap();
        assert!(logs.iter().any(|log| {
            log.action == "control.secrets.retire"
                && log.detail["retired"] == 1
                && log.detail["remaining"] == 1
        }));
    }
}
