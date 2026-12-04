use super::*;
use crate::compute::{ComputeState, ParsedSpec};
use compute_api::responses::ComputeStatus;
use std::sync::Condvar;
use tokio::sync::oneshot;

fn spec() -> ParsedSpec {
    let mut parsed = ParsedSpec::try_from(crate::dsg_roles::tests::fixture()).unwrap();
    parsed.spec.endpoint_id = Some("ep-original".into());
    parsed.endpoint_storage_addr = Some("127.0.0.1:6509".into());
    parsed.endpoint_storage_token = Some("isolated-storage-token".into());
    parsed
}

fn running() -> ComputeState {
    let mut state = ComputeState::new();
    state.replace_spec(spec());
    state.status = ComputeStatus::Running;
    state
}

#[tokio::test]
async fn original_prewarm_driver_completion_is_joined() {
    let driver = spawn(async { Ok(()) });
    finish_lfc_connection(driver, LFC_CONTROL_TIMEOUT)
        .await
        .unwrap();
}

#[tokio::test]
async fn original_prewarm_driver_timeout_aborts_and_joins() {
    struct DriverDropped(Option<oneshot::Sender<()>>);

    impl Drop for DriverDropped {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    let (started, observed_start) = oneshot::channel();
    let (dropped, mut observed_drop) = oneshot::channel();
    let driver = spawn(async move {
        let _witness = DriverDropped(Some(dropped));
        let _ = started.send(());
        std::future::pending().await
    });
    observed_start.await.unwrap();

    let error = finish_lfc_connection(driver, Duration::ZERO)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("did not close before its deadline"));
    observed_drop.try_recv().unwrap();
}

#[test]
fn admission_requires_running_compute_and_original_spec() {
    let mut state = running();
    for status in [
        ComputeStatus::Empty,
        ComputeStatus::ConfigurationPending,
        ComputeStatus::Init,
        ComputeStatus::Configuration,
        ComputeStatus::Failed,
        ComputeStatus::TerminationPendingFast,
        ComputeStatus::TerminationPendingImmediate,
        ComputeStatus::Terminated,
        ComputeStatus::RefreshConfigurationPending,
        ComputeStatus::RefreshConfiguration,
    ] {
        state.status = status;
        assert!(begin_original_prewarm(&mut state, None).is_err());
        assert!(matches!(
            state.lfc_prewarm_state,
            LfcPrewarmState::NotPrewarmed
        ));
    }
    state.status = ComputeStatus::Running;
    state.pspec = None;
    assert!(begin_original_prewarm(&mut state, None).is_err());
    assert!(matches!(
        state.lfc_prewarm_state,
        LfcPrewarmState::NotPrewarmed
    ));
}

#[test]
fn invalid_source_does_not_publish_a_running_task_or_allow_offload() {
    let mut state = running();
    state.pspec.as_mut().unwrap().endpoint_storage_token = None;
    assert!(begin_original_prewarm(&mut state, None).is_err());
    assert!(matches!(
        state.lfc_prewarm_state,
        LfcPrewarmState::Failed { .. }
    ));
    assert!(begin_original_offload(&mut state, OffloadRequest::Manual).is_err());
    assert!(matches!(state.lfc_offload_state, LfcOffloadState::NotOffloaded));
}

#[test]
fn active_prewarm_excludes_manual_and_periodic_offload() {
    let mut state = running();
    let (_, original) = begin_original_prewarm(&mut state, None).unwrap().unwrap();
    for request in [OffloadRequest::Manual, OffloadRequest::Periodic] {
        assert!(begin_original_offload(&mut state, request).unwrap().is_none());
    }
    assert!(matches!(state.lfc_offload_state, LfcOffloadState::NotOffloaded));
    assert!(!original.is_cancelled());
}

#[test]
fn active_offload_excludes_prewarm_and_duplicate_offload() {
    let mut state = running();
    let (source, original) = begin_original_offload(&mut state, OffloadRequest::Periodic)
        .unwrap()
        .unwrap();
    assert!(source.url.ends_with("/ep-original/lfc_state"));
    assert!(begin_original_prewarm(&mut state, None).unwrap().is_none());
    assert!(begin_original_offload(&mut state, OffloadRequest::Manual)
        .unwrap()
        .is_none());
    assert!(!original.is_cancelled());
}

#[test]
fn uncertain_original_exit_blocks_both_operations_after_spec_replacement() {
    let mut state = running();
    state.lfc_prewarm_state = LfcPrewarmState::Failed {
        error: "original exit unconfirmed".into(),
    };
    state.lfc_prewarm_exit = OriginalPrewarmExit::unconfirmed_reservation();
    state.replace_spec(spec());
    assert!(begin_original_prewarm(&mut state, None).is_err());
    assert!(begin_original_offload(&mut state, OffloadRequest::Manual).is_err());
    assert!(begin_original_offload(&mut state, OffloadRequest::Periodic)
        .unwrap()
        .is_none());
}

fn original_witness() -> Arc<OriginalPrewarmWitness> {
    let mut connection = tokio_postgres::Config::new();
    connection.user("original-maintenance").dbname("original-db");
    Arc::new(OriginalPrewarmWitness {
        proof: OriginalPrewarmProof::Task(
            task::Ticket::parse(format!("0000000000000001:{}", "a".repeat(64))).unwrap(),
        ),
        connection,
    })
}

#[test]
fn lost_reservation_reply_keeps_protection_without_a_ticket_to_observe() {
    let mut exit = OriginalPrewarmExit::unconfirmed_reservation();
    assert!(exit.begin_observation(Instant::now()).is_none());
    assert!(!exit.finish_observation(&original_witness(), true));
    assert!(exit.is_unconfirmed());
}

#[test]
fn exact_backend_witness_recovers_only_its_lost_reservation() {
    let guard = task::Ticket::parse(format!("0000000000000002:{}", "b".repeat(64))).unwrap();
    let original = Arc::new(OriginalPrewarmWitness {
        proof: OriginalPrewarmProof::Reservation(guard),
        connection: tokio_postgres::Config::new(),
    });
    let mut exit = OriginalPrewarmExit::with_witness(original.clone());
    let now = Instant::now();
    let observer = exit.begin_observation(now).unwrap();
    assert!(Arc::ptr_eq(&observer, &original));
    assert!(!exit.finish_observation(&original_witness(), true));
    assert!(!exit.finish_observation(&observer, false));
    assert!(exit.is_unconfirmed());
    let again = exit.begin_observation(now + LFC_CONTROL_TIMEOUT).unwrap();
    assert!(exit.finish_observation(&again, true));
    assert!(!exit.is_unconfirmed());
}

#[test]
fn original_exit_observation_is_single_flight_and_rate_limited() {
    let original = original_witness();
    let mut exit = OriginalPrewarmExit::with_witness(original.clone());
    let now = Instant::now();
    let observer = exit.begin_observation(now).unwrap();
    assert!(Arc::ptr_eq(&observer, &original));
    assert!(exit.begin_observation(now + LFC_CONTROL_TIMEOUT).is_none());
    assert!(!exit.finish_observation(&original_witness(), true));
    assert!(!exit.finish_observation(&observer, false));
    assert!(exit.is_unconfirmed());
    assert!(exit.begin_observation(now).is_none());
    let retry = exit.begin_observation(now + LFC_CONTROL_TIMEOUT).unwrap();
    assert!(Arc::ptr_eq(&retry, &original));
    assert!(exit.finish_observation(&retry, true));
    assert!(!exit.is_unconfirmed());
}

#[test]
fn original_observer_cannot_clear_a_successor_and_keeps_the_failure_outcome() {
    let mut state = running();
    let original = original_witness();
    let successor = original_witness();
    let now = Instant::now();
    state.lfc_prewarm_exit = OriginalPrewarmExit::with_witness(original);
    let old_observer = state.lfc_prewarm_exit.begin_observation(now).unwrap();
    state.lfc_prewarm_exit = OriginalPrewarmExit::with_witness(successor.clone());
    let new_observer = state.lfc_prewarm_exit.begin_observation(now).unwrap();
    state.lfc_prewarm_state = LfcPrewarmState::Failed { error: "original response lost".into() };
    state.replace_spec(spec());
    assert!(!state.lfc_prewarm_exit.finish_observation(&old_observer, true));
    assert!(state.lfc_prewarm_exit.is_unconfirmed());
    assert!(Arc::ptr_eq(&new_observer, &successor));
    assert!(state.lfc_prewarm_exit.finish_observation(&new_observer, true));
    assert!(!state.lfc_prewarm_exit.is_unconfirmed());
    assert!(matches!(state.lfc_prewarm_state, LfcPrewarmState::Failed { .. }));
    assert!(begin_original_prewarm(&mut state, None).unwrap().is_some());
}

#[test]
fn periodic_offload_preserves_previous_snapshot_after_quiescent_prewarm_failure() {
    for outcome in [
        LfcPrewarmState::Failed { error: "invalid snapshot".into() },
        LfcPrewarmState::Cancelled,
    ] {
        let mut state = running();
        state.lfc_prewarm_state = outcome;
        assert!(begin_original_offload(&mut state, OffloadRequest::Periodic)
            .unwrap()
            .is_none());
        assert!(begin_original_offload(&mut state, OffloadRequest::Manual)
            .unwrap()
            .is_some());
    }
}

#[test]
fn spec_replacement_cancels_original_offload_and_keeps_its_source() {
    let mut state = running();
    let (source, token) = begin_original_offload(&mut state, OffloadRequest::Manual)
        .unwrap()
        .unwrap();
    let mut successor = spec();
    successor.spec.endpoint_id = Some("ep-successor".into());
    successor.endpoint_storage_token = Some("successor-storage-token".into());
    state.replace_spec(successor);
    assert!(token.is_cancelled());
    assert!(source.url.ends_with("/ep-original/lfc_state"));
    assert_eq!(source.token, "isolated-storage-token");
    assert!(matches!(state.lfc_offload_state, LfcOffloadState::Offloading));
    assert!(begin_original_prewarm(&mut state, None).unwrap().is_none());
}

#[test]
fn busy_attempt_preserves_original_token_and_source() {
    let mut state = running();
    let (source, token) = begin_original_prewarm(&mut state, None).unwrap().unwrap();
    assert!(
        begin_original_prewarm(&mut state, Some("ep-other".into()))
            .unwrap()
            .is_none()
    );
    assert!(source.url.ends_with("/ep-original/lfc_state"));
    assert!(!token.is_cancelled());
    state.lfc_prewarm_token.cancel();
    assert!(token.is_cancelled());
}

#[test]
fn replacing_spec_cancels_original_without_borrowing_new_source() {
    let mut state = running();
    let (source, token) = begin_original_prewarm(&mut state, Some("ep-source".into()))
        .unwrap()
        .unwrap();
    let original_url = source.url.clone();
    let mut successor = spec();
    successor.timeline_id = "ffffffffffffffffffffffffffffffff".parse().unwrap();
    successor.spec.endpoint_id = Some("ep-successor".into());
    successor.endpoint_storage_token = Some("successor-storage-token".into());
    state.replace_spec(successor);
    assert!(token.is_cancelled());
    assert!(matches!(
        state.lfc_prewarm_state,
        LfcPrewarmState::Prewarming
    ));
    assert_eq!(source.url, original_url);
    assert!(source.url.ends_with("/ep-source/lfc_state"));
    assert_eq!(source.token, "isolated-storage-token");
    assert!(begin_original_prewarm(&mut state, None).unwrap().is_none());
}

#[test]
fn lifecycle_changes_cancel_but_never_claim_original_exit() {
    for status in [
        ComputeStatus::ConfigurationPending,
        ComputeStatus::Configuration,
        ComputeStatus::RefreshConfigurationPending,
        ComputeStatus::RefreshConfiguration,
        ComputeStatus::TerminationPendingFast,
        ComputeStatus::TerminationPendingImmediate,
        ComputeStatus::Terminated,
        ComputeStatus::Failed,
    ] {
        let mut state = running();
        let (_, original) = begin_original_prewarm(&mut state, None).unwrap().unwrap();
        state.set_status(status, &Condvar::new());
        assert!(original.is_cancelled());
        assert!(matches!(
            state.lfc_prewarm_state,
            LfcPrewarmState::Prewarming
        ));
    }
}

#[test]
fn returning_to_running_does_not_revive_or_replace_cancelled_task() {
    let mut state = running();
    let (_, original) = begin_original_prewarm(&mut state, None).unwrap().unwrap();
    let changed = Condvar::new();
    state.set_status(ComputeStatus::ConfigurationPending, &changed);
    state.set_status(ComputeStatus::Running, &changed);
    assert!(original.is_cancelled());
    assert!(begin_original_prewarm(&mut state, None).unwrap().is_none());
}

#[test]
fn successor_uses_a_new_token_only_after_original_terminal_result() {
    let mut state = running();
    let (_, original) = begin_original_prewarm(&mut state, None).unwrap().unwrap();
    state.replace_spec(spec());
    assert!(begin_original_prewarm(&mut state, None).unwrap().is_none());
    // 只有原执行路径的已核终态才可覆盖 Prewarming；取消信号本身不写终态。
    state.lfc_prewarm_state = LfcPrewarmState::Cancelled;
    let (_, successor) = begin_original_prewarm(&mut state, None).unwrap().unwrap();
    assert!(original.is_cancelled());
    assert!(!successor.is_cancelled());
}

#[test]
fn central_lakebase_spec_update_cancels_the_original_task() {
    let mut state = running();
    let (_, original) = begin_original_prewarm(&mut state, None).unwrap().unwrap();
    ComputeNode::set_spec(&crate::dsg_roles::tests::parameters(), &mut state, spec());
    assert!(original.is_cancelled());
    assert!(matches!(
        state.lfc_prewarm_state,
        LfcPrewarmState::Prewarming
    ));
}

#[test]
fn configuration_cancel_between_query_completion_and_publication_wins() {
    let mut state = running();
    begin_original_prewarm(&mut state, None).unwrap().unwrap();
    // 模拟原 SQL 已返回，但 future 尚未取得终态发布锁。
    let completed = LfcPrewarmState::Completed {
        total: 7,
        prewarmed: 7,
        skipped: 0,
        state_download_time_ms: 1,
        uncompress_time_ms: 1,
        prewarm_time_ms: 1,
        pageserver_acknowledged_pages: None,
    };
    state.replace_spec(spec());
    finish_original_prewarm(&mut state, completed);
    assert!(matches!(
        state.lfc_prewarm_state,
        LfcPrewarmState::Cancelled
    ));
}

#[test]
fn cancelled_unknown_execution_remains_failure_when_published() {
    let mut state = running();
    begin_original_prewarm(&mut state, None).unwrap().unwrap();
    state.set_status(ComputeStatus::TerminationPendingFast, &Condvar::new());
    finish_original_prewarm(
        &mut state,
        LfcPrewarmState::Failed {
            error: "original worker exit remains unconfirmed".into(),
        },
    );
    assert!(matches!(
        state.lfc_prewarm_state,
        LfcPrewarmState::Failed { .. }
    ));
}
