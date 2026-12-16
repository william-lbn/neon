"""只核对本次串行 Cargo 结果，不能从一次不完整的发现清单推算所需用例。"""
from hashlib import sha256
import json
from pathlib import Path
import re
import sys


# 全名按 Cargo 目标分开固定。共享夹具的同名单测必须在各自的目标中通过。
TARGETS = {
    "dsg_admission": ("compute_api", 3, (
        "admission_context_matches_native_pg_vectors",
        "admission_request_is_strict_lossless_and_closure_does_not_claim_no_effect",
        "admission_response_binds_full_context_action_and_current_fact",
    )),
    "dsg_admission_lease": ("compute_api", 2, (
        "rearm_history_preserves_expiry_and_unknown_without_current_service_authority",
        "renewal_proof_requires_exact_native_context",
    )),
    "dsg_admission_continuation": ("compute_api", 5, (
        "continuation_capacity_proof_requires_selected_version",
        "continuation_capacity_vectors_and_independent_digests",
        "continuation_json_rejects_missing_null_duplicate_case_and_unknown",
        "continuation_requires_native_close_and_exact_selection",
        "continuation_vectors_and_independent_digests",
    )),
    "dsg_admission_continuation_native": ("compute_api", 4, (
        "closure_overtakes_unreceived_open_without_replaying_or_skipping_open_revisions",
        "continuation_capacity_race_recovers_same_owner_and_preserves_resize",
        "continuation_native_unreceived_applied_conflict_and_repeated_owners",
        "dsg_cluster::explicit_elf_source_lock_requires_both_original_source_and_bytes",
    )),
    "dsg_shared_cost": ("compute_api", 1, (
        "shared_cost_requires_same_snapshot_and_checked_deduplicated_totals",
    )),
    "dsg_postgres_client": ("compute_api", 14, (
        "admission_close_observer_while_resize_is_inflight",
        "admission_native_contract_pending_and_explicit_fenced_closure",
        "dropped_future_preserves_original_intent_fence",
        "dsg_cluster::explicit_elf_source_lock_requires_both_original_source_and_bytes",
        "fatal_execution_reconnects_only_with_original_immutable_intent",
        "independent_issuer_fence_preserves_unknown_intent_and_rejects_old_epoch",
        "independent_sessions_expected_identity_and_extension_membership_are_required",
        "issuer_fence_reaches_observer_while_old_execution_is_blocked",
        "new_boot_returns_stale_and_cannot_silently_release_old_intent",
        "observer_cancels_while_execution_is_blocked",
        "response_timeout_keeps_exact_original_body_and_does_not_cancel_execution",
        "retirement_drops_only_the_owned_execution_session",
        "round_trip_history_and_quoted_schema",
        "sql_error_after_commit_is_unconfirmed_until_full_replay",
    )),
    "dsg_http": ("compute_tools", 32, (
        "admission_routes_require_execution_scope_and_strict_original_intents",
        "array_authority_routes_require_signed_body_and_separate_scope",
        "body_limits_duplicates_types_and_unknown_fields_are_rejected_before_sql",
        "credential_and_request_instance_epoch_are_bound_before_sql",
        "initialization_route_requires_dedicated_auth_and_published_native_proof",
        "internal_server_never_exposes_dsg_routes",
        "issuer_fence_route_binds_signed_epoch_before_sql",
        "key_selection_is_unique_algorithm_bound_and_fail_closed",
        "managed_configure_rejects_storage_rebinding_before_state_change",
        "missing_legacy_and_wrong_signature_never_gain_hadron_bypass",
        "native_admission_capacity_continuation_http_preserves_version_and_owner",
        "native_admission_continuation_http_checks_owner_and_retained_predecessor",
        "native_admission_http_original_receipts_and_fenced_closure",
        "native_admission_lease_http_cas_expiry_and_explicit_rearm",
        "native_backend_fatal_is_unconfirmed_and_does_not_create_new_execution_session",
        "native_bad_config_keeps_old_observation_and_blocks_new_resize",
        "native_connection_state_requires_formal_upgrade_and_real_postmaster_ack",
        "native_dropped_handler_preserves_fence_and_independent_cancel",
        "native_dsm_state_requires_formal_member_and_retains_payload_budget",
        "native_prepared_state_requires_formal_member_and_keeps_retained_slot",
        "native_restart_rejects_cached_discovery_and_stale_intent_cannot_bypass_fence",
        "native_shared_cost_http_binds_current_pg_and_preserves_control_state",
        "native_tcp_round_trip_history_and_data_integrity",
        "native_transaction_finish_keeps_commit_callback_inflight_until_done",
        "native_work_state_http_requires_formal_upgrade_and_same_instance",
        "process_birth_route_requires_control_scope_before_root_query",
        "rearm_status_route_rejects_unauthorized_and_duplicate_original_fields",
        "resource_routes_require_control_scope_and_frozen_instance_before_uds",
        "resource_state_route_has_separate_control_scope",
        "rsa_and_mixed_jwks_use_only_the_matching_declared_algorithm",
        "signed_claims_require_strict_scope_time_audience_compute_and_structure",
        "support::dsg_cluster::explicit_elf_source_lock_requires_both_original_source_and_bytes",
    )),
}


def require(value, message):
    if not value:
        raise ValueError(message)


def read(path):
    require(not path.is_symlink() and path.is_file() and path.stat().st_nlink == 1
            and 0 < path.stat().st_size <= 64 << 20, "缺少原始普通文件或输出超限")
    return path.read_bytes()


def output(directory, step, package, suite):
    status = read(directory / (step + ".exit"))
    require(status == b"0\n", "Cargo 未正常退出")
    raw = read(directory / (step + ".log"))
    require(raw.endswith(b"\n") and not re.search(rb"[\x00-\x08\x0b-\x1f\x7f]", raw), "输出截断或含控制字符")
    rows = [row for row in raw.decode("utf-8").splitlines() if row.strip()]
    prefix = "libs/compute_api" if package == "compute_api" else "compute_tools"
    header = re.compile(r" *Running (?:" + prefix + r"/)?tests/" + suite
                        + r"\.rs \(((?:[^()\n]+/)?deps/" + suite + r"-[0-9a-f]{16})\)")
    hits = [(i, header.fullmatch(row)) for i, row in enumerate(rows) if header.fullmatch(row)]
    require(len(hits) == 1, "必须出现唯一且匹配的 Cargo 测试程序")
    index, match = hits[0]
    for row in rows[:index]:
        require(not row.lstrip().startswith(("Running ", "Doc-tests ", "running ", "test ", "FAILED",
                                            "failures:", "error:", "error[", "DSGA failure fixture retained:"))
                and not row.endswith(": test"), "出现额外执行或失败记录")
    return match[1], rows[index + 1:], {"sha256": sha256(raw).hexdigest(), "exit": 0}


def verify(root, package, suite, *, listing_only=False):
    require(suite in TARGETS, "未知测试目标")
    owner, count, names = TARGETS[suite]
    require(owner == package and count == len(set(names)) == len(names), "包名或固定测试集错误")
    directory = root / suite
    require(directory.is_dir() and not directory.is_symlink(), "目标目录无效")
    files = {"list.log", "list.exit"}
    if not listing_only:
        files |= {"run.log", "run.exit"}
    require({f.name for f in directory.iterdir()} == files, "目标文件缺失或混入旧输出")
    executable, rows, listing = output(directory, "list", package, suite)
    unit = "test" if count == 1 else "tests"
    require(len(rows) == count + 1 and rows[-1] == f"{count} {unit}, 0 benchmarks"
            and sorted(rows[:-1]) == sorted(n + ": test" for n in names), "编译清单不符")
    if listing_only:
        return
    actual, rows, run = output(directory, "run", package, suite)
    require(actual == executable, "列举与执行的 Cargo 测试程序路径不同")
    require(len(rows) == count + 2 and rows[0] == f"running {count} {unit}", "执行数量不符")
    require(sorted(rows[1:-1]) == sorted("test " + n + " ... ok" for n in names),
            "用例未逐项通过或有重复、跨目标记录")
    require(re.fullmatch(r"test result: ok\. " + str(count)
                         + r" passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in [0-9]+(?:\.[0-9]+)?s",
                         rows[-1]), "执行汇总不符")
    return dict(package=package, passed=count, namesSHA256=sha256("\n".join(sorted(names)).encode()).hexdigest(),
                listing=listing, run=run)


def main(args):
    require(len(args) in (2, 4), "参数数量错误")
    stage, path, *target = args
    root = Path(path)
    require(root.is_dir() and not root.is_symlink(), "原件目录无效")
    if stage in ("list", "run"):
        require(len(target) == 2, "缺少测试目标")
        verify(root, *target, listing_only=stage == "list")
        return
    require(stage == "final" and not target, "未知阶段")
    require({d.name for d in root.iterdir()} == set(TARGETS) and len(TARGETS) == 7, "目标集合不符")
    results = {name: verify(root, owner, name) for name, (owner, _, _) in TARGETS.items()}
    require(sum(value["passed"] for value in results.values()) == 61, "全量测试数量错误")
    with (root / "summary.json").open("x", encoding="utf-8") as stream:
        json.dump(dict(scope="PG17_RUST_CLIENT_LOGS_ONLY", passed=61, targets=results,
                       productionQualified=False), stream, sort_keys=True)
        stream.write("\n")
    print("PG17 Rust client gate passed. 7 targets, 61 tests, zero skipped or filtered.")


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (ValueError, OSError) as exc:
        raise SystemExit("Rust client 原始记录核验失败，请核对本批私有输出") from exc
