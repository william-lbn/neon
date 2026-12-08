//! Original-Operation prewarm on the existing authenticated Compute management plane.
use std::{sync::Arc, time::Duration};

use axum::{Extension, extract::State, response::Response};
use compute_api::{
    dsg_auth::DsgHttpClaims,
    dsg_control::{DsgInstanceIdentity, DsgOperationKey, prewarm_provider_operation_digest},
    dsg_state::DsgSnapshot,
};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use utils::id::{TenantId, TimelineId};
use utils::shard::{ShardCount, ShardIndex, ShardStripeSize};
use uuid::Uuid;

use crate::{
    compute::ComputeNode,
    compute_prewarm::{ManagedPrewarmStart, ManagedPrewarmState, ProviderCredentials, ScopedPageServiceEndpoint},
    http::{JsonResponse, extract::Json},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    protocol_version: u32,
    origin: Uuid,
    key: DsgOperationKey,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopedStart {
    intent: Intent,
    operation_digest: String,
    provider_endpoints: Vec<ScopedPageServiceEndpoint>,
    worker_credentials: Vec<Vec<String>>,
}

#[derive(Serialize)]
struct Origin {
    protocol_version: u32,
    origin: Uuid,
    instance: DsgInstanceIdentity,
}

#[derive(Serialize)]
struct ProviderPlan {
    protocol_version: u32,
    scope: &'static str,
    origin: Uuid,
    key: DsgOperationKey,
    operation_digest: String,
    tenant_id: TenantId,
    timeline_id: TimelineId,
    shard_count: ShardCount,
    stripe_size: Option<ShardStripeSize>,
    shards: Vec<ShardIndex>,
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

fn build_provider_plan(
    intent: Intent,
    tenant_id: TenantId,
    timeline_id: TimelineId,
    shard_count: ShardCount,
    stripe_size: Option<ShardStripeSize>,
    mut shards: Vec<ShardIndex>,
) -> anyhow::Result<ProviderPlan> {
    shards.sort_unstable();
    let operation_digest = prewarm_provider_operation_digest(
        &intent.key,
        intent.origin.as_bytes(),
        tenant_id,
        timeline_id,
        shard_count,
        stripe_size,
        &shards,
    )?;
    Ok(ProviderPlan {
        protocol_version: 1,
        scope: "compute_prewarm_provider_plan",
        origin: intent.origin,
        key: intent.key,
        operation_digest,
        tenant_id,
        timeline_id,
        shard_count,
        stripe_size,
        shards,
    })
}

pub(super) async fn provider_plan(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
    Json(intent): Json<Intent>,
) -> Response {
    if let Err(code) = authorize(&intent, &claims, true) {
        return JsonResponse::error(code, "invalid original prewarm provider plan identity");
    }
    let lifecycle = compute.dsg_suspension.read().await;
    if *lifecycle {
        return JsonResponse::error(StatusCode::CONFLICT, "original Compute is suspending");
    }
    match current_owner(&compute, &claims).await {
        Ok(owner) if owner.admission_open && owner.instance == intent.key.instance => {}
        Ok(_) => return JsonResponse::error(StatusCode::CONFLICT, "original PG is not open"),
        Err(response) => return response,
    }
    let state = compute.state.lock().unwrap();
    if state.lfc_prewarm_origin != intent.origin {
        return JsonResponse::error(StatusCode::CONFLICT, "original Compute process changed");
    }
    let Some(spec) = state.pspec.as_ref() else {
        return JsonResponse::error(StatusCode::SERVICE_UNAVAILABLE, "original Compute scope unavailable");
    };
    let storage = &spec.pageserver_conninfo;
    if storage.shards.values().any(|shard| {
        !shard.pageservers.iter().any(|target| target.libpq_url.is_some())
    }) {
        return JsonResponse::error(StatusCode::CONFLICT, "original page transport unavailable");
    }
    let plan = build_provider_plan(
        intent,
        spec.tenant_id,
        spec.timeline_id,
        storage.shard_count,
        storage.stripe_size,
        storage.shards.keys().copied().collect(),
    );
    match plan {
        Ok(plan) => JsonResponse::success(StatusCode::OK, plan),
        Err(_) => JsonResponse::error(StatusCode::CONFLICT, "original storage layout differs"),
    }
}

pub(super) async fn start(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
    Json(intent): Json<Intent>,
) -> Response {
    start_original(&compute, &claims, intent, None).await
}

pub(super) async fn start_scoped(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
    Json(request): Json<ScopedStart>,
) -> Response {
    let ScopedStart { intent, operation_digest, provider_endpoints, worker_credentials } = request;
    if let Err(code) = authorize(&intent, &claims, true) {
        return JsonResponse::error(code, "invalid original prewarm intent");
    }
    let Ok(provider) = ProviderCredentials::new(operation_digest, provider_endpoints, worker_credentials) else {
        return JsonResponse::error(StatusCode::BAD_REQUEST, "invalid original prewarm Worker credentials");
    };
    let Some(ca) = std::env::var_os("NEON_DSG_PREWARM_CA_FILE").map(std::path::PathBuf::from) else {
        return JsonResponse::error(StatusCode::SERVICE_UNAVAILABLE, "original prewarm trust source unavailable");
    };
    if !ca.is_absolute() || !tokio::fs::metadata(&ca).await
        .is_ok_and(|meta| meta.is_file() && (1..=65536).contains(&meta.len()))
    {
        return JsonResponse::error(StatusCode::SERVICE_UNAVAILABLE, "original prewarm trust source unavailable");
    }
    start_original(&compute, &claims, intent, Some(provider)).await
}

async fn start_original(
    compute: &Arc<ComputeNode>,
    claims: &DsgHttpClaims,
    intent: Intent,
    provider: Option<ProviderCredentials>,
) -> Response {
    if let Err(code) = authorize(&intent, claims, true) {
        return JsonResponse::error(code, "invalid original prewarm intent");
    }
    if compute.managed_prewarm_origin() != intent.origin {
        return receipt(StatusCode::CONFLICT, intent, "unknown");
    }
    match current_owner(compute, claims).await {
        Ok(owner) if owner.instance == intent.key.instance && (provider.is_none() || owner.admission_open) => {}
        Ok(_) => return receipt(StatusCode::CONFLICT, intent, "unknown"),
        Err(error) => return error,
    }
    match compute.start_managed_prewarm(intent.origin, intent.key.clone(), provider) {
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
    use utils::shard::ShardNumber;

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
    fn managed_prewarm_provider_plan_freezes_original_storage_layout() {
        let tenant: TenantId = "11111111111111111111111111111111".parse().unwrap();
        let timeline: TimelineId = "22222222222222222222222222222222".parse().unwrap();
        let shard_count = ShardCount(2);
        let zero = ShardIndex { shard_number: ShardNumber(0), shard_count };
        let one = ShardIndex { shard_number: ShardNumber(1), shard_count };
        let stripe = Some(ShardStripeSize(64));
        let reversed = build_provider_plan(request(), tenant, timeline, shard_count, stripe, vec![one, zero]).unwrap();
        let ordered = build_provider_plan(request(), tenant, timeline, shard_count, stripe, vec![zero, one]).unwrap();
        assert_eq!(reversed.operation_digest, ordered.operation_digest);
        assert_eq!(reversed.shards, vec![zero, one]);
        assert_eq!(reversed.operation_digest.len(), 64);
        assert_eq!(reversed.scope, "compute_prewarm_provider_plan");
        assert!(build_provider_plan(request(), tenant, timeline, shard_count, stripe, vec![zero, zero]).is_err());
        let different_stripe = build_provider_plan(
            request(), tenant, timeline, shard_count, Some(ShardStripeSize(128)), vec![zero, one],
        ).unwrap();
        assert_ne!(different_stripe.operation_digest, ordered.operation_digest);
        let mut other_operation = request();
        other_operation.key.instance.pg_boot_id = DsgUint64::new(743);
        let other = build_provider_plan(other_operation, tenant, timeline, shard_count, stripe, vec![zero, one]).unwrap();
        assert_ne!(other.operation_digest, ordered.operation_digest);
        let foreign = build_provider_plan(request(), tenant, TimelineId::generate(), shard_count, stripe, vec![zero, one]).unwrap();
        assert_ne!(foreign.operation_digest, ordered.operation_digest);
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
