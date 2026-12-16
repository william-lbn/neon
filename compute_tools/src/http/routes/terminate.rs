use crate::compute::{ComputeNode, ComputeState, PG_PID, forward_postmaster_termination};
use crate::http::JsonResponse;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum_extra::extract::OptionalQuery;
use compute_api::responses::{ComputeStatus, TerminateMode, TerminateResponse};
use http::StatusCode;
use serde::Deserialize;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use tokio::task;
use tracing::info;

#[derive(Deserialize, Default)]
pub struct TerminateQuery {
    mode: TerminateMode,
}

enum TerminationAction {
    Reply(Response),
    ExitEmpty,
    Forward,
}

// 与配置请求共用状态锁。只有仍有原 Postmaster 槽的 Running 实例才能进入等待。
// PID 只用于排除已注销的槽，不是发送许可；发送仍须在 SIGNAL_GATE 下重新取槽。
fn admit_termination(
    state: &mut ComputeState,
    changed: &Condvar,
    mode: TerminateMode,
    lakebase: bool,
    registered: &AtomicU32,
) -> TerminationAction {
    match state.status {
        ComputeStatus::Terminated => TerminationAction::Reply(JsonResponse::success(
            StatusCode::CREATED,
            TerminateResponse {
                lsn: state.terminate_flush_lsn,
            },
        )),
        ComputeStatus::Empty
            if lakebase && state.pspec.is_none() && registered.load(Ordering::SeqCst) == 0 =>
        {
            // 在释放锁和延迟退出之前关闭 configure 准入，不让新配置撞上已安排的退出。
            state.set_status(mode.into(), changed);
            TerminationAction::ExitEmpty
        }
        ComputeStatus::Running => {
            let pid = registered.load(Ordering::SeqCst);
            if !(2..=i32::MAX as u32).contains(&pid) {
                return TerminationAction::Reply(termination_response(Ok(None)));
            }
            state.set_status(mode.into(), changed);
            TerminationAction::Forward
        }
        status => TerminationAction::Reply(JsonResponse::invalid_status(status)),
    }
}

/// Terminate the compute.
pub(in crate::http) async fn terminate(
    State(compute): State<Arc<ComputeNode>>,
    OptionalQuery(terminate): OptionalQuery<TerminateQuery>,
) -> Response {
    let mode = terminate.unwrap_or_default().mode;
    let action = {
        let Ok(mut state) = compute.state.lock() else {
            return termination_response(Ok(None));
        };
        admit_termination(
            &mut state,
            &compute.state_changed,
            mode,
            compute.params.lakebase_mode,
            &PG_PID,
        )
    };
    match action {
        TerminationAction::Reply(response) => return response,
        TerminationAction::ExitEmpty => {
            info!("terminating empty compute - will exit process");
            // Retain the existing response grace period for an unconfigured Lakebase compute.
            tokio::spawn(async {
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                info!("exiting process after terminating empty compute");
                std::process::exit(0);
            });
            return StatusCode::OK.into_response();
        }
        TerminationAction::Forward => forward_postmaster_termination(false),
    }
    info!("sent signal and notified waiters");

    // Check the terminal state under the same lock as its LSN, including
    // when the main thread finished before this blocking task first ran.
    let outcome =
        task::spawn_blocking(move || wait_for_termination(&compute.state, &compute.state_changed))
            .await;
    termination_response(outcome)
}

fn still_waiting(status: ComputeStatus) -> bool {
    !matches!(status, ComputeStatus::Terminated | ComputeStatus::Failed)
}

fn wait_for_termination(
    state: &Mutex<ComputeState>,
    changed: &Condvar,
) -> Option<TerminateResponse> {
    // Intermediate notifications and spurious wakeups carry no exit proof.
    let state = changed
        .wait_while(state.lock().ok()?, |s| still_waiting(s.status))
        .ok()?;
    if state.status != ComputeStatus::Terminated {
        return None;
    }
    Some(TerminateResponse {
        lsn: state.terminate_flush_lsn,
    })
}

fn termination_response(outcome: Result<Option<TerminateResponse>, task::JoinError>) -> Response {
    match outcome {
        Ok(Some(response)) => {
            info!("terminated Postgres");
            JsonResponse::success(StatusCode::OK, response)
        }
        Ok(None) | Err(_) => JsonResponse::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "compute termination unconfirmed",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use utils::lsn::Lsn;

    fn assert_unconfirmed(response: Response) {
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(axum::body::to_bytes(response.into_body(), 4096))
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"], "compute termination unconfirmed");
        assert!(value.get("lsn").is_none());
    }

    #[test]
    fn failed_termination_rejects_stale_lsn() {
        let mut state = ComputeState::new();
        state.terminate_flush_lsn = Some(Lsn(42));
        state.status = ComputeStatus::Failed;
        assert!(!still_waiting(state.status));
        let outcome = wait_for_termination(&Mutex::new(state), &Condvar::new());
        assert_unconfirmed(termination_response(Ok(outcome)));
    }

    #[test]
    fn termination_wait_ignores_intermediate_states() {
        for status in [
            ComputeStatus::Running,
            ComputeStatus::TerminationPendingFast,
            ComputeStatus::TerminationPendingImmediate,
            ComputeStatus::RefreshConfiguration,
        ] {
            assert!(still_waiting(status));
        }
        assert!(!still_waiting(ComputeStatus::Terminated));
        for lsn in [None, Some(Lsn(42))] {
            let mut state = ComputeState::new();
            state.status = ComputeStatus::Terminated;
            state.terminate_flush_lsn = lsn;
            let reply = wait_for_termination(&Mutex::new(state), &Condvar::new()).unwrap();
            assert_eq!(reply.lsn, lsn);
            assert_eq!(
                termination_response(Ok(Some(reply))).status(),
                StatusCode::OK
            );
        }
    }

    #[test]
    fn termination_join_error_cannot_acknowledge() {
        let outcome = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let waiter = task::spawn(std::future::pending::<Option<TerminateResponse>>());
                waiter.abort();
                waiter.await
            });
        assert!(matches!(&outcome, Err(error) if error.is_cancelled()));
        assert_unconfirmed(termination_response(outcome));
    }

    #[test]
    fn unconfigured_compute_cannot_enter_a_postmaster_wait() {
        for mode in [TerminateMode::Fast, TerminateMode::Immediate] {
            let changed = Condvar::new();
            for (lakebase, pid) in [(false, 0), (false, 42), (true, 42)] {
                let mut state = ComputeState::new();
                let action =
                    admit_termination(&mut state, &changed, mode, lakebase, &AtomicU32::new(pid));
                let TerminationAction::Reply(response) = action else {
                    panic!("unconfirmed Empty accepted");
                };
                assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
                assert_eq!(state.status, ComputeStatus::Empty);
                assert!(state.terminate_flush_lsn.is_none());
            }
        }
    }

    #[test]
    fn empty_exit_closes_configuration_before_releasing_state() {
        let mut state = ComputeState::new();
        let changed = Condvar::new();
        let slot = AtomicU32::new(0);
        assert!(matches!(
            admit_termination(&mut state, &changed, TerminateMode::Fast, true, &slot),
            TerminationAction::ExitEmpty
        ));
        assert_eq!(state.status, ComputeStatus::TerminationPendingFast);
        let TerminationAction::Reply(response) =
            admit_termination(&mut state, &changed, TerminateMode::Immediate, true, &slot)
        else {
            panic!("duplicate delayed exit");
        };
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(state.status, ComputeStatus::TerminationPendingFast);
        assert!(state.terminate_flush_lsn.is_none());
    }

    #[test]
    fn retired_postmaster_never_forwards_or_replies_with_a_stale_lsn() {
        for pid in [0, 1, i32::MAX as u32 + 1, u32::MAX] {
            for lakebase in [false, true] {
                let mut state = ComputeState::new();
                state.status = ComputeStatus::Running;
                state.terminate_flush_lsn = Some(Lsn(11));
                let TerminationAction::Reply(response) = admit_termination(
                    &mut state,
                    &Condvar::new(),
                    TerminateMode::Immediate,
                    lakebase,
                    &AtomicU32::new(pid),
                ) else {
                    panic!("retired slot was accepted");
                };
                assert_unconfirmed(response);
                assert_eq!(state.status, ComputeStatus::Running);
                assert_eq!(state.terminate_flush_lsn, Some(Lsn(11)));
            }
        }
    }

    #[test]
    fn termination_claim_is_unique_and_terminal_reply_needs_no_live_slot() {
        let changed = Condvar::new();
        for (mode, next) in [
            (TerminateMode::Fast, TerminateMode::Immediate),
            (TerminateMode::Immediate, TerminateMode::Fast),
        ] {
            let mut state = ComputeState::new();
            state.status = ComputeStatus::Running;
            let slot = AtomicU32::new(42);
            assert!(matches!(
                admit_termination(&mut state, &changed, mode, false, &slot),
                TerminationAction::Forward
            ));
            let expected: ComputeStatus = mode.into();
            assert_eq!(state.status, expected);
            let TerminationAction::Reply(rejected) =
                admit_termination(&mut state, &changed, next, false, &slot)
            else {
                panic!("second termination was forwarded");
            };
            assert_eq!(rejected.status(), StatusCode::PRECONDITION_FAILED);
            assert_eq!(state.status, expected);
            slot.store(0, Ordering::SeqCst);
            state.terminate_flush_lsn = Some(Lsn(42));
            state.set_status(ComputeStatus::Terminated, &changed);
            let TerminationAction::Reply(response) =
                admit_termination(&mut state, &changed, next, false, &slot)
            else {
                panic!("lost completed termination");
            };
            assert_eq!(response.status(), StatusCode::CREATED);
            let body = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(axum::body::to_bytes(response.into_body(), 4096))
                .unwrap();
            let response: TerminateResponse = serde_json::from_slice(&body).unwrap();
            assert_eq!(response.lsn, Some(Lsn(42)));
            assert_eq!(state.status, ComputeStatus::Terminated);
        }
    }
}
