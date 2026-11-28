use crate::http::JsonResponse;
use axum::response::{IntoResponse, Response};
use axum::{Json, http::StatusCode};
use axum_extra::extract::OptionalQuery;
use compute_api::responses::{LfcOffloadState, LfcPrewarmState};
type Compute = axum::extract::State<std::sync::Arc<crate::compute::ComputeNode>>;

pub(in crate::http) async fn prewarm_state(compute: Compute) -> Json<LfcPrewarmState> {
    Json(compute.lfc_prewarm_state())
}

// Following functions are marked async for axum, as it's more convenient than wrapping these
// in async lambdas at call site

pub(in crate::http) async fn offload_state(compute: Compute) -> Json<LfcOffloadState> {
    Json(compute.lfc_offload_state())
}

#[derive(serde::Deserialize)]
pub struct PrewarmQuery {
    pub from_endpoint: String,
}

pub(in crate::http) async fn prewarm(
    compute: Compute,
    OptionalQuery(query): OptionalQuery<PrewarmQuery>,
) -> Response {
    match compute.prewarm_lfc(query.map(|q| q.from_endpoint)) {
        Ok(true) => StatusCode::ACCEPTED.into_response(),
        Ok(false) => JsonResponse::error(
            StatusCode::TOO_MANY_REQUESTS,
            "A cache task or promotion owns this compute",
        ),
        Err(_) => JsonResponse::error(
            StatusCode::CONFLICT,
            "Compute is not ready for LFC prewarm",
        ),
    }
}

pub(in crate::http) async fn offload(compute: Compute) -> Response {
    match compute.offload_lfc() {
        Ok(true) => StatusCode::ACCEPTED.into_response(),
        Ok(false) => JsonResponse::error(
            StatusCode::TOO_MANY_REQUESTS,
            "A cache task or promotion owns this compute",
        ),
        Err(_) => JsonResponse::error(
            StatusCode::CONFLICT,
            "Compute is not ready for LFC offload",
        ),
    }
}

pub(in crate::http) async fn cancel_prewarm(compute: Compute) -> StatusCode {
    compute.cancel_prewarm();
    StatusCode::ACCEPTED
}
