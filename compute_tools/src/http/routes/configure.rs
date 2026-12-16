use std::sync::Arc;

use axum::extract::State;
use axum::response::Response;
use compute_api::requests::ConfigurationRequest;
use compute_api::responses::{ComputeStatus, ComputeStatusResponse};
use http::StatusCode;
use tokio::sync::oneshot::error::RecvError;

use crate::compute::{ComputeNode, ParsedSpec};
use crate::http::JsonResponse;
use crate::http::extract::Json;

// Accept spec in JSON format and request compute configuration. If anything
// goes wrong after we set the compute status to `ConfigurationPending` and
// update compute state with new spec, we basically leave compute in the
// potentially wrong state. That said, it's control-plane's responsibility to
// watch compute state after reconfiguration request and to clean restart in
// case of errors.
pub(in crate::http) async fn configure(
    State(compute): State<Arc<ComputeNode>>,
    request: Json<ConfigurationRequest>,
) -> Response {
    let pspec = match ParsedSpec::try_from(request.0.spec) {
        Ok(p) => p,
        Err(e) => return JsonResponse::error(StatusCode::BAD_REQUEST, e),
    };

    // The mutex covers admission, spec replacement, and reply registration.
    // Release it before awaiting the outcome, even if the caller disconnects.
    let completed = {
        let mut state = compute.state.lock().unwrap();
        if !matches!(state.status, ComputeStatus::Empty | ComputeStatus::Running) {
            return JsonResponse::invalid_status(state.status);
        }

        // 不允许把启动预算改变伪装成在线SIGHUP配置成功；拒绝前不修改现有spec/状态。
        if state.status == ComputeStatus::Running {
            let previous = state
                .pspec
                .as_ref()
                .and_then(|p| p.spec.dynamic_shared_buffers.as_ref());
            if let Err(error) = compute_api::dynamic_shared_buffers::validate_reconfigure(
                previous,
                pspec.spec.dynamic_shared_buffers.as_ref(),
            ) {
                return JsonResponse::error(StatusCode::CONFLICT, error);
            }
            // 存储位置/配置UUID可随官方通知更新；tenant/timeline属于原Compute
            // 绑定，在修改spec/状态前拒绝改绑，不能等PG运行后再由初始化GET发现。
            if let Err(error) = compute.verify_dsg_storage(&pspec) {
                return JsonResponse::error(StatusCode::CONFLICT, error);
            }
        }

        // Pass the tracing span to the main thread that performs the startup,
        // so that the start_compute operation is considered a child of this
        // configure request for tracing purposes.
        state.startup_span = Some(tracing::Span::current());

        if compute.params.lakebase_mode {
            ComputeNode::set_spec(&compute.params, &mut state, pspec);
        } else {
            state.replace_spec(pspec);
        }

        state.begin_configuration(&compute.state_changed)
    };

    configuration_response(completed.await)
}

fn configuration_response(outcome: Result<ComputeStatusResponse, RecvError>) -> Response {
    match outcome {
        Ok(body) if body.status == ComputeStatus::Running => {
            JsonResponse::success(StatusCode::OK, body)
        }
        Ok(body) if body.status == ComputeStatus::Failed => {
            let err = body.error.as_deref().unwrap_or("unknown error");
            JsonResponse::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("compute configuration failed: {err:?}"),
            )
        }
        Ok(body) => JsonResponse::invalid_status(body.status),
        Err(_) => JsonResponse::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "compute configuration ended without a result",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compute::ComputeState;
    use std::sync::Condvar;
    use tokio::sync::oneshot::error::TryRecvError;

    #[test]
    fn failure_before_first_poll_is_retained() {
        let changed = Condvar::new();
        let mut state = ComputeState::new();
        let mut reply = state.begin_configuration(&changed);
        state.set_status(ComputeStatus::Init, &changed);
        state.set_failed_status(anyhow::anyhow!("startup failed"), &changed);
        // A refresh can be accepted from Failed before the handler is polled.
        state.set_status(ComputeStatus::RefreshConfigurationPending, &changed);
        state.set_status(ComputeStatus::Running, &changed);
        let failed = reply.try_recv().unwrap();
        assert_eq!(failed.status, ComputeStatus::Failed);
        assert!(failed.error.unwrap().contains("startup failed"));
    }

    #[test]
    fn failed_online_reconfigure_without_details_returns_error() {
        let changed = Condvar::new();
        let mut state = ComputeState::new();
        state.set_status(ComputeStatus::Running, &changed);
        let mut reply = state.begin_configuration(&changed);
        state.set_status(ComputeStatus::Configuration, &changed);
        // The online configurator publishes Failed without an anyhow error.
        state.set_status(ComputeStatus::Failed, &changed);
        let outcome = reply.try_recv().unwrap();
        assert_eq!(outcome.status, ComputeStatus::Failed);
        assert!(outcome.error.is_none());
        assert_eq!(
            configuration_response(Ok(outcome)).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn successive_requests_cannot_consume_each_others_reply() {
        let changed = Condvar::new();
        let mut state = ComputeState::new();
        let mut first = state.begin_configuration(&changed);
        state.set_status(ComputeStatus::Running, &changed);
        let mut second = state.begin_configuration(&changed);
        state.set_status(ComputeStatus::Configuration, &changed);
        state.set_failed_status(anyhow::anyhow!("second failed"), &changed);
        assert_eq!(second.try_recv().unwrap().status, ComputeStatus::Failed);
        let success = first.try_recv().unwrap();
        assert_eq!(success.status, ComputeStatus::Running);
        assert!(success.error.is_none());
    }

    #[test]
    fn only_terminal_status_can_complete_configuration() {
        let changed = Condvar::new();
        for next in [ComputeStatus::Init, ComputeStatus::Configuration] {
            let mut state = ComputeState::new();
            let mut reply = state.begin_configuration(&changed);
            assert_eq!(state.status, ComputeStatus::ConfigurationPending);
            assert!(matches!(reply.try_recv(), Err(TryRecvError::Empty)));
            changed.notify_all();
            state.set_status(next, &changed);
            assert!(matches!(reply.try_recv(), Err(TryRecvError::Empty)));
            state.set_status(ComputeStatus::Running, &changed);
            assert_eq!(reply.try_recv().unwrap().status, ComputeStatus::Running);
        }
    }

    #[test]
    fn detached_snapshot_has_no_reply_authority() {
        let changed = Condvar::new();
        let mut state = ComputeState::new();
        let mut reply = state.begin_configuration(&changed);
        let mut snapshot = state.clone();
        snapshot.set_status(ComputeStatus::Running, &changed);
        assert!(matches!(reply.try_recv(), Err(TryRecvError::Empty)));
        drop(state);
        assert!(matches!(reply.try_recv(), Err(TryRecvError::Closed)));
    }

    #[test]
    fn abandoned_request_does_not_cancel_compute_or_poison_reconfigure() {
        let changed = Condvar::new();
        let mut state = ComputeState::new();
        drop(state.begin_configuration(&changed));
        state.set_status(ComputeStatus::Running, &changed);
        let mut reply = state.begin_configuration(&changed);
        state.set_status(ComputeStatus::Running, &changed);
        assert_eq!(reply.try_recv().unwrap().status, ComputeStatus::Running);
    }

    #[test]
    fn shutdown_does_not_report_success() {
        let changed = Condvar::new();
        for status in [
            ComputeStatus::TerminationPendingFast,
            ComputeStatus::TerminationPendingImmediate,
            ComputeStatus::Terminated,
        ] {
            let mut state = ComputeState::new();
            let mut reply = state.begin_configuration(&changed);
            state.set_status(status, &changed);
            assert_eq!(reply.try_recv().unwrap().status, status);
        }
    }
}
