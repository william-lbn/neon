//! Original-Operation prewarm on the existing authenticated Compute management plane.
use std::{sync::Arc, time::Duration};

use axum::{Extension, extract::State, response::Response};
use compute_api::{
    dsg_auth::DsgHttpClaims,
    dsg_control::{DsgInstanceIdentity, DsgOperationKey},
    dsg_state::DsgSnapshot,
};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    compute::ComputeNode,
    compute_prewarm::{ManagedPrewarmStart, ManagedPrewarmState},
    http::{JsonResponse, extract::Json},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    protocol_version: u32,
    origin: Uuid,
    key: DsgOperationKey,
}

#[derive(Serialize)]
struct Origin {
    protocol_version: u32,
    origin: Uuid,
    instance: DsgInstanceIdentity,
}

#[derive(Serialize)]
struct Receipt {
    protocol_version: u32,
    scope: &'static str,
    release_authorized: bool,
    origin: Uuid,
    key: DsgOperationKey,
    state: &'static str,
}

fn receipt(code: StatusCode, intent: Intent, state: &'static str) -> Response {
    JsonResponse::create_response(
        code,
        Receipt {
            protocol_version: 1,
            scope: "compute_local_prewarm_task",
            release_authorized: false,
            origin: intent.origin,
            key: intent.key,
            state,
        },
    )
}

fn local_state(state: ManagedPrewarmState) -> &'static str {
    match state {
        ManagedPrewarmState::Admitted => "admitted",
        ManagedPrewarmState::Running => "running",
        ManagedPrewarmState::StopRequested => "stop_requested",
        ManagedPrewarmState::LocalExited => "local_exited",
        ManagedPrewarmState::Unknown => "unknown",
    }
}

fn same_instance(instance: &DsgInstanceIdentity, claims: &DsgHttpClaims) -> bool {
    instance.vm_uid == claims.vm_uid && instance.compute_instance_id == claims.compute_instance_id
}

fn authorize(intent: &Intent, claims: &DsgHttpClaims, start: bool) -> Result<(), StatusCode> {
    if intent.protocol_version != 1 || intent.origin.is_nil() || intent.key.validate().is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    claims.authorize_key(&intent.key, start).map_err(|_| StatusCode::FORBIDDEN)
}

async fn current_owner(compute: &ComputeNode, claims: &DsgHttpClaims) -> Result<DsgSnapshot, Response> {
    let operation = async {
        let client = super::client(compute, claims, false).await?;
        client.memory_status().await.map_err(|_| {
            JsonResponse::error(StatusCode::SERVICE_UNAVAILABLE, "original prewarm boot unavailable")
        })
    };
    let Ok(fact) = tokio::time::timeout(Duration::from_secs(3), operation).await else {
        return Err(JsonResponse::error(StatusCode::SERVICE_UNAVAILABLE, "original prewarm boot unavailable"));
    };
    let fact = fact?;
    if !same_instance(&fact.observed.instance, claims) || fact.observed.issuer_floor_epoch != claims.issuer_epoch {
        return Err(JsonResponse::error(StatusCode::CONFLICT, "original prewarm owner differs"));
    }
    Ok(fact.observed)
}

pub(super) async fn origin(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
) -> Response {
    match current_owner(&compute, &claims).await {
        Ok(owner) => JsonResponse::success(StatusCode::OK, Origin {
            protocol_version: 1,
            origin: compute.managed_prewarm_origin(),
            instance: owner.instance,
        }),
        Err(error) => error,
    }
}

pub(super) async fn start(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
    Json(intent): Json<Intent>,
) -> Response {
    if let Err(code) = authorize(&intent, &claims, true) {
        return JsonResponse::error(code, "invalid original prewarm intent");
    }
    if compute.managed_prewarm_origin() != intent.origin {
        return receipt(StatusCode::CONFLICT, intent, "unknown");
    }
    match current_owner(&compute, &claims).await {
        Ok(owner) if owner.instance == intent.key.instance => {}
        Ok(_) => return receipt(StatusCode::CONFLICT, intent, "unknown"),
        Err(error) => return error,
    }
    match compute.start_managed_prewarm(intent.origin, intent.key.clone()) {
        Ok(ManagedPrewarmStart::Accepted(state)) => {
            receipt(StatusCode::ACCEPTED, intent, local_state(state))
        }
        Ok(ManagedPrewarmStart::Stale) => receipt(StatusCode::CONFLICT, intent, "unknown"),
        Ok(ManagedPrewarmStart::Busy) => receipt(StatusCode::TOO_MANY_REQUESTS, intent, "busy"),
        Err(_) => receipt(StatusCode::CONFLICT, intent, "unavailable"),
    }
}

fn observe(compute: &Arc<ComputeNode>, claims: &DsgHttpClaims, intent: Intent, cancel: bool) -> Response {
    if let Err(code) = authorize(&intent, claims, false) {
        return JsonResponse::error(code, "invalid original prewarm identity");
    }
    let Ok(spec) = compute.dsg_spec() else {
        return receipt(StatusCode::SERVICE_UNAVAILABLE, intent, "unknown");
    };
    if spec.vm_uid != claims.vm_uid || spec.compute_instance_id != claims.compute_instance_id {
        return JsonResponse::error(StatusCode::FORBIDDEN, "wrong Compute identity");
    }
    let state = compute.observe_managed_prewarm(intent.origin, &intent.key, cancel);
    let code = if state == ManagedPrewarmState::Unknown { StatusCode::CONFLICT } else { StatusCode::OK };
    receipt(code, intent, local_state(state))
}

pub(super) async fn status(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
    Json(intent): Json<Intent>,
) -> Response {
    observe(&compute, &claims, intent, false)
}

pub(super) async fn cancel(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
    Json(intent): Json<Intent>,
) -> Response {
    observe(&compute, &claims, intent, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use compute_api::dsg_control::DsgUint64;
    use serde_json::json;

    fn request() -> Intent {
        serde_json::from_value(json!({
            "protocol_version": 1,
            "origin": "a4548b83-9c31-43e8-97de-74d1c8bb2312",
            "key": {
                "instance": {"vm_uid":"original-vm","compute_instance_id":"original-compute","pg_boot_id":"742"},
                "issuer_epoch":"3", "revision":"12", "operation_id":{"high":"26","low":"117"}
            }
        })).unwrap()
    }

    fn claims() -> DsgHttpClaims {
        serde_json::from_value(json!({
            "aud":"neon-dsga", "scope":"compute_ctl:dsga", "compute_id":"endpoint",
            "vm_uid":"original-vm", "compute_instance_id":"original-compute", "issuer_epoch":"3",
            "exp":130, "nbf":100
        })).unwrap()
    }

    #[test]
    fn managed_prewarm_intent_preserves_owner_generation_and_original_instance() {
        let mut intent = request();
        let mut issuer = claims();
        assert_eq!(authorize(&intent, &issuer, true), Ok(()));
        issuer.issuer_epoch = DsgUint64::new(4);
        assert_eq!(authorize(&intent, &issuer, false), Ok(()));
        assert_eq!(authorize(&intent, &issuer, true), Err(StatusCode::FORBIDDEN));
        intent.key.instance.vm_uid = "replacement-vm".into();
        assert_eq!(authorize(&intent, &issuer, false), Err(StatusCode::FORBIDDEN));
        intent = request();
        intent.key.instance.pg_boot_id = DsgUint64::new(0);
        assert_eq!(authorize(&intent, &issuer, false), Err(StatusCode::BAD_REQUEST));
        intent = request();
        intent.origin = Uuid::nil();
        assert_eq!(authorize(&intent, &issuer, false), Err(StatusCode::BAD_REQUEST));
        issuer = claims();
        issuer.scope = compute_api::dsg_auth::DSG_HTTP_INITIALIZATION_SCOPE.into();
        assert_eq!(authorize(&request(), &issuer, false), Err(StatusCode::FORBIDDEN));
    }

    #[tokio::test]
    async fn managed_prewarm_local_receipt_has_no_budget_release_authority() {
        let response = receipt(StatusCode::OK, request(), local_state(ManagedPrewarmState::LocalExited));
        let raw = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let decoded: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded["scope"], "compute_local_prewarm_task");
        assert_eq!(decoded["release_authorized"], false);
        assert_eq!(decoded["state"], "local_exited");
        assert_eq!(decoded["key"]["instance"]["pg_boot_id"], "742");
    }
}
