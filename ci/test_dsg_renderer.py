#!/usr/bin/env python3
"""新鲜Go Renderer与真实Rust Compute解析器的定向门禁，不启动PG/VM/部署。"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import tempfile

from test_dsg_creation_plan import fingerprint, run


GO_PACKAGE = "github.com/william-lbn/control-plane/api/internal/control"
GO_TOP = {
    "TestDSGARendererDeterministicPrimaryAndReplicaSafety",
    "TestDSGARendererFreezesLogicalBufferDemandFromFlavor",
    "TestDSGARendererFreezesSlotWALKeepForWriter",
    "TestDSGARendererRejectsUnsafeInputsWithoutPartialOutput",
    "TestDSGARendererUsesOriginalUIDAndImmutableCreationBarrier",
    "TestDSGARendererNativeContractExport",
}
MODES = {"read_write": "Primary", "read_only": "Replica"}
UNSAFE = {"pg_version", "budget", "vm", "owner_md5", "probe_plaintext",
          "no_public_key", "zero_public_key", "catalog_sql", "catalog_policy"}
GO_SUB = ({"TestDSGARendererDeterministicPrimaryAndReplicaSafety/" + k for k in MODES}
          | {"TestDSGARendererRejectsUnsafeInputsWithoutPartialOutput/" + k for k in UNSAFE})
RUST_CASE = "go_safe_renderer_is_accepted_by_actual_compute_parser"


def unique_fields(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise RuntimeError("Renderer记录含重复字段")
    return result


def go_passes(log):
    # Go map 不保证子例顺序。按完整包、父子名和真实 run/pass 配对，不合并重复执行。
    running, passed = set(), set()
    started = ended = False
    for line in log.read_text().splitlines():
        event = json.loads(line, object_pairs_hook=unique_fields)
        action = event["Action"]
        if action == "build-output" and not started and "Test" not in event:
            continue
        if event.get("Package") != GO_PACKAGE or ended:
            raise RuntimeError("Renderer包或事件边界不符")
        if action == "start" and not started and "Test" not in event:
            started = True
        elif started and action == "output":
            continue
        elif started and "Test" in event:
            name = event["Test"]
            parent, sep, _ = name.partition("/")
            if name not in GO_TOP | GO_SUB or (sep and parent not in running):
                raise RuntimeError("Renderer用例或父例不符")
            if action == "run" and name not in running | passed:
                running.add(name)
            elif action == "pass" and name in running:
                running.remove(name)
                passed.add(name)
            else:
                raise RuntimeError("Renderer用例重复、失败、跳过或执行顺序异常")
        elif started and action == "pass" and not running:
            ended = True
        else:
            raise RuntimeError("Renderer包执行异常")
    if not ended or passed != GO_TOP | GO_SUB:
        raise RuntimeError("Renderer用例未完整实际执行")
    return passed


def read_contract(path):
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600
            or info.st_uid != os.getuid() or info.st_nlink != 1):
        raise RuntimeError("Renderer样本文件必须为本轮私有普通文件")
    data = path.read_bytes()
    samples = json.loads(data, object_pairs_hook=unique_fields)
    if (not isinstance(samples, list) or len(samples) != 2
            or any(not isinstance(s, dict) or set(s) != {"name", "config"} for s in samples)
            or {s["name"]: s["config"]["spec"]["mode"] for s in samples} != MODES):
        raise RuntimeError("必须由本次Go Renderer同时输出主/只读原生配置")
    return data, (info.st_dev, info.st_ino, info.st_ctime_ns)


def check_rust(log):
    # 严格核对单例名称和唯一汇总，拒绝同名片段、过滤、跳过和拼接的旧结果。
    rows = [line for line in log.read_text().splitlines() if line.startswith(("running ", "test "))]
    if (len(rows) != 3 or rows[:2] != ["running 1 test", f"test {RUST_CASE} ... ok"]
            or not re.fullmatch(r"test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; "
                                r"0 filtered out; finished in [0-9]+(?:\.[0-9]+)?s", rows[2])):
        raise RuntimeError("真实Rust Compute解析器未执行通过")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("control_plane", type=Path)
    parser.add_argument("--report-dir", type=Path)
    args = parser.parse_args()
    neon = Path(__file__).resolve().parents[1]
    control = args.control_plane.resolve()
    sources = [
        control / "api/internal/control/dsga_renderer.go",
        control / "api/internal/control/dsga_renderer_test.go",
        control / "api/internal/control/dsga_creation.go",
        control / "api/internal/control/dsga_creation_plan.go",
        control / "api/internal/control/dsga_creation_plan_test.go",
        control / "api/internal/control/dsga_creation_test.go",
        control / "api/internal/control/dsga_storage_client_test.go",
        control / "api/internal/control/dsga_runtime_release_test.go",
        control / "api/internal/control/dsga_runtime_release.go",
        control / "api/internal/control/dsga_project_reservation.go",
        control / "api/internal/control/dsga_cache_supply.go",
        control / "api/internal/control/dsga_generic_guest.go",
        control / "api/internal/control/dsga_vm.go",
        control / "api/internal/control/cluster.go",
        control / "api/internal/functionsql/identity.go",
        control / "api/go.mod",
        control / "api/go.sum",
        neon / "compute_tools/tests/dsg_renderer_contract.rs",
        neon / "compute_tools/src/compute.rs",
        neon / "compute_tools/src/dsg_roles.rs",
        neon / "libs/compute_api/src/dynamic_shared_buffers.rs",
        neon / "libs/compute_api/src/dsg_control.rs",
        neon / "libs/compute_api/src/spec.rs",
        neon / "libs/compute_api/src/responses.rs",
        Path(__file__).resolve(),
        Path(__file__).with_name("test_dsg_creation_plan.py"),
    ]
    before = fingerprint(sources)
    if args.report_dir:
        report = args.report_dir.resolve()
        report.mkdir(mode=0o700)
    else:
        report = Path(tempfile.mkdtemp(prefix="neon-dsga-renderer-"))
    print(f"renderer evidence: {report}", flush=True)
    contract = report / "go-renderer.json"
    env = os.environ.copy()
    env["NEON_DSGA_RENDERER_CONTRACT"] = str(contract)
    metadata = {"status": "running", "source_sha256": before}
    try:
        # 新增Renderer用例及与已有创建屏障的组合；不重跑未变的旧plan/PG/SDK测试。
        run(["go", "test", "-race", "-count=1", "-timeout=90s", "-json",
             "./internal/control", "-run", "^TestDSGARenderer"],
            control / "api", env, report / "go.jsonl", 180)
        passed = go_passes(report / "go.jsonl")
        data, identity = read_contract(contract)
        run(["cargo", "test", "--locked", "--color=never", "-p", "compute_tools", "--test", "dsg_renderer_contract",
             RUST_CASE, "--", "--ignored", "--exact", "--color=never"],
            neon, env, report / "rust.log", 600)
        check_rust(report / "rust.log")
        if read_contract(contract) != (data, identity):
            raise RuntimeError("Rust消费前后Renderer样本已变化")
        metadata.update(status="passed", go_package=GO_PACKAGE,
                        go_top_level_passed=len(passed & GO_TOP), go_subtests_passed=len(passed & GO_SUB),
                        go_pass_events=len(passed), rust_case=RUST_CASE, rust_passed=1, samples=2,
                        contract_sha256=hashlib.sha256(data).hexdigest())
    finally:
        metadata["source_unchanged"] = before == fingerprint(sources)
        if metadata["status"] == "running" or not metadata["source_unchanged"]:
            metadata["status"] = "failed"
        (report / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    if not metadata["source_unchanged"]:
        raise RuntimeError("验证中源码已变，不能认证最终代码")
    print("Renderer Go6 + 11 subtests + Rust1 passed; 2 fresh modes, zero skip/ignored/filtered", flush=True)


if __name__ == "__main__":
    main()
