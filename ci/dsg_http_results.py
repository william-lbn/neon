"""Offline dsg_go_http gate. Only parse bytes. The caller binds packages, binaries and exits."""
import hashlib
import re

# Standalone Go test binaries print unqualified names. The caller must independently bind
# these import paths to the two -c builds and to the exact executables used by Rust.
COMPUTE_PACKAGE = "github.com/neondatabase/autoscaling/pkg/dsga/compute"
BUDGET_PACKAGE = "github.com/neondatabase/autoscaling/pkg/dsga/budget"
_CHAIN = "TestNativeComputeHTTPChain"
_RESIZE = "TestNativeResizeRecovery"
_RETAIN = "TestNativeRetainedServiceUsesOriginalBudgetWithoutResize"
_QUIESCE = "TestNativeQuiesceConsumptionKeepsRetainedPayload"
_LOCK = "support::dsg_cluster::explicit_elf_source_lock_requires_both_original_source_and_bytes"

# Each Rust case owns its nested Go stdout. Never satisfy a case from a sibling's log.
_PLAN = {
    "native_go_compute_sql_round_trip_and_lost_response": (_CHAIN, 2),
    "native_go_connection_ack_keeps_raw_management_and_original_pending": ("TestNativeConnectionState", 1),
    "native_go_dsm_state_keeps_payload_budget_and_original_pending": ("TestNativeDSMState", 1),
    "native_go_prepared_state_keeps_retained_slot_and_original_pending": ("TestNativePreparedState", 1),
    "native_go_quiesce_consumes_real_close_and_keeps_retained_costs": (_QUIESCE, 1),
    "native_go_rejected_resize_barrier_preserves_original": ("TestNativeRejectedResizeBarrier", 1),
    "native_go_resize_recovery_keeps_unknown_and_isolates_expired_result": (_RESIZE, 3),
    "native_go_retained_budget_reopens_original_id_and_fences_late_close": (_RETAIN, 1),
    "native_go_terminal_reconcile_without_resize_replay": ("TestNativeTerminalReconcile", 1),
    "native_go_work_state_reads_actual_sql_without_clearing_pending": ("TestNativeWorkState", 1),
    _LOCK: (None, 0),
}
COMPUTE = tuple(sorted(name for name, _ in _PLAN.values() if name and name != _QUIESCE))
BUDGET = (_QUIESCE,)
_OWNER = "DSGA_NATIVE_OWNER_LOOP epoch=2 buffers=4096 journal=recorded replay=confirmed"
_RECOVERY = (("unreceived", "isolated_unknown"), ("committed", "committed"), ("expired", "isolated_unknown"))
_RETAINED = "native retained budget ID switch, lost reply readback and late close isolation verified without Resize"
_HEADER = re.compile(r" *Running (?:compute_tools/)?tests/dsg_go_http\.rs "
                     r"\((?:[^()\n]+/)?deps/dsg_go_http-[0-9a-f]{16}\)")
_SUMMARY = re.compile(r"test result: ok\. 11 passed; 0 failed; 0 ignored; 0 measured; "
                      r"0 filtered out; finished in [0-9]+\.[0-9]{2}s")


def _need(ok, reason):
    if not ok:
        raise ValueError(reason)


def _digest(data):
    return hashlib.sha256(data).hexdigest()


def _lines(data, limit):
    _need(type(data) is bytes and 0 < len(data) <= limit and data.endswith(b"\n"), "incomplete bytes")
    _need(not re.search(rb"[\x00-\x08\x0b-\x1f\x7f]", data), "control character")
    try:
        return data[:-1].decode("utf-8").split("\n")
    except UnicodeError:
        raise ValueError("invalid encoding") from None


def _lists(compute_list, budget_list, rust_list):
    _need(sorted(_lines(compute_list, 65536)) == list(COMPUTE), "compute list")
    _need(_lines(budget_list, 65536) == list(BUDGET), "budget list")
    rows = [v for v in _lines(rust_list, 65536) if v]
    _need(len(rows) == 12 and rows[-1] == "11 tests, 0 benchmarks"
          and sorted(rows[:-1]) == sorted(k + ": test" for k in _PLAN), "Rust list")
    order = [line[:-6] for line in rows[:-1]]
    report = dict(status="PASS", scope="LISTS_ONLY", productionQualified=False,
                  computeListed=len(COMPUTE), budgetListed=len(BUDGET), rustListed=len(order),
                  rustPassed=0, goPassed=0, ownerLoops=0, computeListSHA256=_digest(compute_list),
                  budgetListSHA256=_digest(budget_list), rustListSHA256=_digest(rust_list))
    return order, report


def verify_lists(compute_list: bytes, budget_list: bytes, rust_list: bytes) -> dict:
    """Compare the two filtered -test.list outputs and Cargo list stdout before execution."""
    return _lists(compute_list, budget_list, rust_list)[1]


def _go_diagnostic(take, name, index):
    # Go testing.T.Logf adds file and line. The owner helper calls t.Helper(), so
    # the log normally points to its native_e2e_test.go caller.
    if name == _CHAIN and index == 0:
        _need(re.fullmatch(r"[ \t]+native_(?:e2e|owner)_test\.go:[1-9][0-9]*: " + re.escape(_OWNER),
                           take()), "owner loop")
    elif name == _RESIZE:
        mode, effect = _RECOVERY[index]
        match = re.fullmatch(r"[ \t]+native_resource_recovery_test\.go:[1-9][0-9]*: "
                             r"actual-budget PG SDK recovery verified: mode=" + mode
                             + " original_proof=" + effect + r" capacity_generation=(0|[1-9][0-9]{0,19})", take())
        _need(match and int(match[1]) < 1 << 64, "resize recovery proof")
    elif name == _RETAIN:
        _need(re.fullmatch(r"[ \t]+native_retained_service_test\.go:[1-9][0-9]*: "
                           + re.escape(_RETAINED), take()), "retained service proof")


def verify(compute_list: bytes, budget_list: bytes, rust_list: bytes, output: bytes) -> dict:
    """Check the merged bytes of the original serial --nocapture Cargo run, without shell banners."""
    order, report = _lists(compute_list, budget_list, rust_list)
    lines = [v for v in _lines(output, 64 << 20) if v]
    headers = [i for i, v in enumerate(lines) if _HEADER.fullmatch(v)]
    _need(len(headers) == 1, "single Rust integration harness")
    for line in lines[:headers[0]]:
        _need(not line.lstrip().startswith(("Running ", "Doc-tests ", "running ", "test ", "error:",
                                            "error[", "failures:", "FAILED", "PASS", "FAIL", "ignored",
                                            "ok", "panic:", "fatal error:", "DSGA failure fixture retained:"))
              and not re.search(r"=== |--- (?:PASS|SKIP|FAIL):|TestNative|DSGA_NATIVE_OWNER_LOOP|"
                                r"test result:|panicked at|WARNING: DATA RACE|: test$|tests, [0-9]+ benchmarks",
                                line), "unexpected preamble")
    _need(output.count(b"DSGA_NATIVE_OWNER_LOOP") == 1, "owner count")
    rows = iter(lines[headers[0] + 1:])

    def take():
        value = next(rows, None)
        _need(value is not None, "truncated result")
        return value

    _need(take() == "running 11 tests", "Rust suite size")
    count = 0
    for case in order:
        name, repeat = _PLAN[case]
        prefix = "test " + case + " ... "
        first = take()
        if not name:
            _need(first == prefix + "ok", "source lock case")
            continue
        # libtest writes a serial prefix with no newline, then run_go_test prints the
        # complete stdout of precisely one -test.v child. A second child starts afresh.
        _need(first.startswith(prefix), "Rust case boundary")
        first = first[len(prefix):]
        for index in range(repeat):
            run = first if index == 0 and first else take()
            _need(run == "=== RUN   " + name, "Go run")
            _go_diagnostic(take, name, index)
            _need(re.fullmatch(r"--- PASS: " + re.escape(name) + r" \([0-9]+\.[0-9]{2}s\)", take()),
                  "Go test result")
            _need(take() == "PASS", "Go process result")
            count += 1
        _need(take() == "ok", "Rust case result")
    _need(count == 13 and _SUMMARY.fullmatch(take()) and next(rows, None) is None, "complete Rust run")
    report.update(scope="LOG_BYTES_ONLY", rustPassed=len(order), goPassed=count, ownerLoops=1,
                  outputSHA256=_digest(output))
    return report
