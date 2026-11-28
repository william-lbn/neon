use crate::http::JsonResponse;
use axum::extract::Json;
use compute_api::responses::PromoteConfig;
use compute_api::spec::ComputeMode;
use http::StatusCode;

pub(in crate::http) async fn promote(
    compute: axum::extract::State<std::sync::Arc<crate::compute::ComputeNode>>,
    Json(cfg): Json<PromoteConfig>,
) -> axum::response::Response {
    let pspec = match crate::compute::ParsedSpec::try_from(cfg.spec) {
        Ok(p) => p,
        Err(e) => return JsonResponse::error(StatusCode::BAD_REQUEST, e),
    };
    if pspec.spec.mode != ComputeMode::Primary || !cfg.wal_flush_lsn.is_valid() {
        return JsonResponse::error(StatusCode::BAD_REQUEST, "primary spec and valid WAL LSN required");
    }
    if let Err(reason) = pspec.validate() {
        return JsonResponse::error(StatusCode::BAD_REQUEST, reason);
    }

    let state = match compute.promote(pspec, cfg.wal_flush_lsn).await {
        Ok(state) => state,
        Err(reason) => return JsonResponse::error(StatusCode::CONFLICT, reason),
    };
    if let compute_api::responses::PromoteState::Failed { error: _ } = state {
        return JsonResponse::create_response(StatusCode::INTERNAL_SERVER_ERROR, state);
    }
    JsonResponse::success(StatusCode::OK, state)
}
