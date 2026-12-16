#!/usr/bin/env python3
"""统一候选发行的运行身份、跨仓源码锁和最终发布资产检查。"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

import compute
import normal_release
import release
import slo_acceptance

ROOT = Path(__file__).resolve().parents[1]


def verify_attempt(tag, arch, allow_legacy=False):
    if release.DSGA_VERSION.fullmatch(tag):
        if arch != "amd64":
            raise ValueError("This unified Helm candidate supports amd64 only")
        return release.validate_current_execution(tag)
    if allow_legacy:
        # 旧主线仍可使用原日期标签；失败 job 单独重跑必须拒绝写旧 attempt 标签。
        run_id, attempt = os.environ.get("GITHUB_RUN_ID", ""), os.environ.get("GITHUB_RUN_ATTEMPT", "")
        if re.fullmatch(r"[1-9][0-9]*", run_id) and re.fullmatch(r"[1-9][0-9]*", attempt):
            if re.fullmatch(rf"[0-9]{{4}}\.[0-9]{{2}}\.[0-9]{{2}}-[0-9]{{6}}-[a-f0-9]{{12}}-r{run_id}-a{attempt}", tag):
                return None
    raise ValueError("Immutable version does not belong to this run/attempt; rerun all jobs")


def _workflow_field(text, *path):
    """只接受仓库现有的两空格分层和单行字段。完整 YAML 语法仍由 actionlint 检查。"""
    # 发行契约用 python3 -BS 离线执行。逐层限定到当前键的子块，排除注释、
    # 其他作业及 run 多行脚本中的示例。禁止在受检层用重复键或别名覆盖。
    lines = [s.rstrip(" ") for s in text.split("\n") if s.strip() and not s.lstrip(" ").startswith("#")]
    for depth, name in enumerate(path):
        fields = {}
        children = None
        for line in lines:
            if line.startswith("  "):
                if children is None:
                    raise ValueError("Unexpected indentation in workflow binding")
                children.append(line[2:])
                continue
            match = re.fullmatch(r"([a-zA-Z_][a-zA-Z0-9_-]*):(?: +(.+))?", line)
            if not match or match[1].lower() in fields:
                raise ValueError("Ambiguous workflow field in " + ".".join(path))
            children = []
            fields[match[1].lower()] = (match[1], match[2], children)
        key, value, lines = fields.get(name.lower(), (None, None, []))
        if key != name:
            break
        if depth + 1 == len(path) and value and not lines:
            return value
        if value is not None:
            break
    raise ValueError("Missing or non-canonical workflow field " + ".".join(path))


def verify_workflow_pins(lock):
    folder = ROOT / ".github/workflows"
    workflow = (folder / "dsga-release.yml").read_text(encoding="utf-8")
    caller = (folder / "pull-request.yml").read_text(encoding="utf-8")
    pg = lock["postgres"]
    if pg["v17"] == pg["v18"]:
        raise ValueError("PG17 and PG18 must use distinct sources")
    if (lock["postgres_repository"] != "william-lbn/postgres"
            or lock["autoscaling_repository"] != "william-lbn/autoscaling"
            or lock["control_plane"]["repository"] != "william-lbn/control-plane"
            or lock["helm_repository"] != "william-lbn/neon-helm"):
        raise ValueError("Workflow source repositories differ from the source lock")
    # 同一仓库有两条内核线。工作流提交、准备阶段导出的版本和被调用方的
    # 源码参数必须在同一作业内对应，不能仅检查文件是否含有全部提交号。
    required = (
        ("postgres-17", "postgres", "build.yml", pg["v17"], "source_sha", "pg17"),
        ("postgres-18", "postgres", "build.yml", pg["v18"], "source_sha", "pg18"),
        ("autoscaling", "autoscaling", "dockerhub.yml", lock["autoscaling_commit"], "source_ref", "autoscaling"),
        ("control-plane", "control-plane", "dsga-control-artifacts.yml", lock["control_plane"]["commit"],
         "source_sha", "control_plane"),
        ("helm", "neon-helm", "dsga-package.yml", lock["helm_commit"], "helm_sha", "helm"),
    )
    for job, repo, filename, commit, parameter, output in required:
        expected = f"william-lbn/{repo}/.github/workflows/{filename}@{commit}"
        source = "${{ needs.prepare.outputs." + output + " }}"
        exported = "${{ steps.meta.outputs." + output + " }}"
        if (not isinstance(commit, str) or not release.SHA.fullmatch(commit) or commit == "0" * 40
                or _workflow_field(workflow, "jobs", job, "uses") != expected
                or _workflow_field(workflow, "jobs", job, "with", parameter) != source
                or _workflow_field(workflow, "jobs", "prepare", "outputs", output) != exported):
            raise ValueError("Reusable workflow differs from pinned source for " + job)
        if job == "postgres-18" and (
                _workflow_field(caller, "jobs", "dsga-pg18", "uses") != expected
                or _workflow_field(caller, "jobs", "dsga-pg18", "with", "source_sha") != commit):
            raise ValueError("PG18 PR gate differs from the release source")
    if _workflow_field(caller, "jobs", "dsga-unified-release", "uses") != "./.github/workflows/dsga-release.yml":
        raise ValueError("Release dispatcher must use the same checkout")


def verify_normal_guest_input_lock(lock, root=ROOT):
    inputs = lock.get("normal_guest_inputs")
    if (not isinstance(inputs, dict) or set(inputs) != {
            "architecture", "build_plan_sha256", "ordinary_package_lock_sha256"}
            or inputs["architecture"] != "linux/amd64"):
        raise ValueError("Invalid normal Guest build input lock")
    for name in ("build_plan_sha256", "ordinary_package_lock_sha256"):
        value = inputs[name]
        if not isinstance(value, str) or not release.SHA256.fullmatch(value) or value == "0" * 64:
            raise ValueError(f"Normal Guest {name} must be an independently pinned SHA256")
    for name, path, label in (
        ("build_plan_sha256", "compute/normal-build-plan-amd64.json", "build plan"),
        ("ordinary_package_lock_sha256", "compute/normal-ordinary-package-lock-amd64.json", "ordinary package lock"),
    ):
        if hashlib.sha256((root / path).read_bytes()).hexdigest() != inputs[name]:
            raise ValueError(f"Normal Guest {label} differs from the locked bytes")
    return inputs


def prepare(arch):
    if arch != "amd64":
        raise ValueError("Unified DSGA Chart templates currently support amd64 only")
    lock = release.LOCK
    release.validate_lock(lock, "dsga")
    compute.validate()
    verify_workflow_pins(lock)
    verify_normal_guest_input_lock(lock)
    version = f"0.2.0-dsga.{os.environ.get('GITHUB_RUN_ID')}.{os.environ.get('GITHUB_RUN_ATTEMPT')}.{arch}"
    verify_attempt(version, arch)
    actual = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if actual != os.environ.get("GITHUB_SHA"):
        raise ValueError("Orchestrator checkout differs from the event commit")
    outputs = {
        "tag": version, "source_commit": actual,
        "autoscaling": lock["autoscaling_commit"], "helm": lock["helm_commit"],
        "control_plane": lock["control_plane"]["commit"],
        "pg17": lock["postgres"]["v17"], "pg18": lock["postgres"]["v18"],
        "postgres_matrix": json.dumps(compute.postgres_matrix(), separators=(",", ":")),
        "binaries": json.dumps({"binary": lock["core_binaries"]}, separators=(",", ":")),
        "compute_components": json.dumps({"include": [{"name": k, "binary": v} for k, v in lock["compute_components"].items()]}, separators=(",", ":")),
        "distribution_artifact": f"dsga-distribution-{version}",
    }
    with open(os.environ["GITHUB_OUTPUT"], "a") as stream:
        for key, value in outputs.items():
            stream.write(f"{key}={value}\n")
    print(f"Pinned candidate {version}; PostgreSQL profiles: {lock['postgres_profiles']}")


def finalize_assets(directory, tag, source_commit, *, expected_normal_guest, guest_evidence_root):
    """只在 images、同 run 原生门禁和 Helm 包都完成后形成一次原子 Release 提交。"""
    verify_attempt(tag, "amd64")
    path = Path(directory)
    raw_manifest = (path / "distribution-manifest.json").read_bytes()
    manifest = json.loads(raw_manifest.decode("utf-8"), object_pairs_hook=normal_release.unique_object)
    if manifest.get("neon_commit") != source_commit or manifest.get("version") != tag:
        raise ValueError("Release assets do not match the exact source/version")
    validated = release.make_manifest(manifest["images"], release.LOCK, tag, "amd64", source_commit, source_commit,
                                      "dsga", manifest.get("autoscaling_capabilities"), manifest.get("postgres_native_validation"))
    fields = ("schema_version", "channel", "architecture", "verification_commit",
              "source_lock", "qualification", "chart_version", "release_tier",
              "vm_system_mode", "vm_system_modes", "execution")
    for key in fields:
        if manifest.get(key) != validated.get(key):
            raise ValueError(f"Release asset contract differs: {key}")
    # 发布前重新读本轮 CI 原文件。不得从 Helm 返回的模式反推调用者意图。
    normal_release.verify_guest_intent(validated, expected_normal_guest, guest_evidence_root)
    manifest_hash = hashlib.sha256(raw_manifest).hexdigest()
    receipt = json.loads((path / "helm-package-receipt.json").read_text())
    control_commit = release.LOCK["control_plane"]["commit"]
    if (receipt.get("release_version") != tag or receipt.get("helm_commit") != release.LOCK["helm_commit"]
            or receipt.get("control_plane_commit") != control_commit
            or receipt.get("distribution_manifest_sha256") != manifest_hash
            or receipt.get("qualification") != manifest["qualification"] or receipt.get("deployed") is not False):
        raise ValueError("Helm package receipt is not bound to this manifest/source/candidate")
    if (path / "autoscaling-capabilities.json").exists():
        if json.loads((path / "autoscaling-capabilities.json").read_text()) != manifest["autoscaling_capabilities"]:
            raise ValueError("Standalone Autoscaling capabilities differ from the validated manifest")
    charts = sorted(path.glob("*.tgz"))
    if not charts:
        raise ValueError("No packaged Helm Charts; cannot publish a unified release")
    # Helm 工作流已经执行 lint/template 和包内锁检查。此处再次校验包名/版本及
    # 全部资产 hash；最终 Release 在完整资产上传前保持 draft，绝不提升 latest。
    expected_charts = {item["file"]: item for item in receipt.get("charts", [])}
    if set(expected_charts) != {chart.name for chart in charts} or len(expected_charts) != len(receipt.get("charts", [])):
        raise ValueError("Helm chart asset set differs from the successful package receipt")
    control_charts = {"neon-control-plane", "neon-storage-gateway"}
    if not all(f"{chart}-{tag}.tgz" in expected_charts for chart in control_charts):
        raise ValueError("Missing required Control Plane Chart in the unified release")
    for chart in charts:
        if not chart.name.endswith(f"-{tag}.tgz"):
            raise ValueError(f"Chart version differs from the image release: {chart.name}")
        item = expected_charts[chart.name]
        chart_name = chart.name.removesuffix(f"-{tag}.tgz")
        expected_commit = control_commit if chart_name in control_charts else release.LOCK["helm_commit"]
        if item.get("chart") != chart_name or item.get("source_commit") != expected_commit:
            raise ValueError(f"Chart source does not match the unified release: {chart.name}")
        if (item.get("sha256") != hashlib.sha256(chart.read_bytes()).hexdigest()
                or item.get("lint") != "pass" or item.get("offline_render") != "pass"):
            raise ValueError(f"Chart package differs from its validation receipt: {chart.name}")
    vm_profile = (
        "PG17、PG18 使用 normal-split-v3，包内保留同次发行的镜像、根盘和组件读回证据。"
        if manifest["schema_version"] == 3
        else "本包使用 legacy VM 系统模式与公开默认内核。"
    )
    notes = f"""# Neon DSGA candidate {tag}

统一源码、镜像与 Helm 候选发行，平台 linux/amd64。

- Neon 提交：{source_commit}
- PostgreSQL 17：{release.LOCK['postgres']['v17']}
- PostgreSQL 18：{release.LOCK['postgres']['v18']}
- Autoscaling：{release.LOCK['autoscaling_commit']}
- Helm：{release.LOCK['helm_commit']}
- Control Plane：{release.LOCK['control_plane']['commit']}
- 镜像数量：{len(manifest['images'])}；Chart 数量：{len(charts)}。
- 同 run 运行 PG17/18 原生内核回归、镜像源码/digest/架构校验、真实 WAL 装载、SQL/存储恢复 smoke、Helm lint/template/打包门禁。
- PG14–17 保留 full profile；PG18 为 dsga-core，包含 PostgreSQL、contrib 与 Neon 必需扩展，不包含尚未联合适配的第三方全扩展集。

{vm_profile} production_ready=false，physical_memory_release_qualified=false。Chart 保持资格门禁关闭，真实物理缩容和三节点验收由 Kubernetes 实测完成。

部署以 distribution-manifest.json 的 image@sha256 引用及配套 Chart/values 为准。文件完整性见 SHA256SUMS；最终运行证据：{release.execution_identity(tag)['run_url']}。
"""
    (path / "RELEASE_NOTES.md").write_text(notes)
    entries = []
    for item in sorted(path.iterdir()):
        if item.name == "SHA256SUMS":
            continue
        if item.is_symlink() or not item.is_file() or not re.fullmatch(r"[A-Za-z0-9_.-]+", item.name):
            raise ValueError(f"Unexpected release asset path: {item.name}")
        entries.append(f"{hashlib.sha256(item.read_bytes()).hexdigest()}  {item.name}")
    (path / "SHA256SUMS").write_text("\n".join(entries) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    plan = sub.add_parser("prepare")
    plan.add_argument("--arch", required=True)
    attempt = sub.add_parser("verify-attempt")
    attempt.add_argument("--tag", required=True)
    attempt.add_argument("--arch", required=True)
    attempt.add_argument("--allow-legacy", action="store_true")
    assets = sub.add_parser("assets")
    assets.add_argument("--directory", required=True)
    assets.add_argument("--tag", required=True)
    assets.add_argument("--source-commit", required=True)
    assets.add_argument("--expected-normal-guest", choices=["true", "false"], required=True)
    assets.add_argument("--guest-evidence-root", type=Path, required=True)
    slo = sub.add_parser("verify-slo", help="Check a calibrated acceptance policy against measurements and their distribution manifest")
    slo.add_argument("--policy", required=True)
    slo.add_argument("--evidence", required=True)
    slo.add_argument("--distribution", required=True)
    args = parser.parse_args()
    if args.command == "prepare":
        prepare(args.arch)
    elif args.command == "verify-attempt":
        verify_attempt(args.tag, args.arch, args.allow_legacy)
    elif args.command == "verify-slo":
        try:
            report = slo_acceptance.verify(args.policy, args.evidence, args.distribution)
        except (KeyError, OSError, TypeError, ValueError) as exc:
            parser.error(str(exc))
        print(json.dumps(report, sort_keys=True))
    else:
        finalize_assets(args.directory, args.tag, args.source_commit,
                        expected_normal_guest=args.expected_normal_guest == "true",
                        guest_evidence_root=args.guest_evidence_root)


if __name__ == "__main__":
    main()
