use super::*;
use crate::compute::{ComputeState, ParsedSpec};
use compute_api::responses::ComputeStatus;
use std::sync::Condvar;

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
