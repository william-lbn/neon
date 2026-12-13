"""Ordinary metadata kernel only. No helper or Huge kernel override is accepted."""

import hashlib
import json
from pathlib import Path
import shutil

LOCK = json.loads(Path(__file__).with_name("ordinary-guard-lock.json").read_bytes())
GUARD = "/neonvm/bin/dsga-resource-guard"
CLOCK = "/neonvm/config/chrony.conf"
PROFILE = "neon-linux-6.12.26-dsga-normal-split-metadata-v1"


def validate(inputs, pinned, sha, sha256):
    lock = LOCK[str(inputs["postgres_major"])]
    base = lock["inputs"]
    replacement = inputs["ordinary_guard"]
    runtime = inputs.get("runtime_elf_sha256", {})
    if (not isinstance(replacement, dict) or set(replacement) != {
            "source_commit", "base_elf_sha256", "elf_sha256", "build_receipt_sha256"}
            or not pinned(replacement["source_commit"], sha)
            or replacement["source_commit"] == base["guest_autoscaling_source"]
            or not pinned(replacement["build_receipt_sha256"], sha256)
            or not pinned(replacement["elf_sha256"], sha256)
            or replacement["elf_sha256"] == replacement["base_elf_sha256"]
            or replacement["base_elf_sha256"] != base["runtime_elf_sha256"]["dsga_resource_guard"]
            or runtime != dict(base["runtime_elf_sha256"], dsga_resource_guard=replacement["elf_sha256"])
            or inputs != dict(base, ordinary_guard=replacement, runtime_elf_sha256=runtime)):
        raise ValueError("Ordinary Guard requires the exact helper-free LFC base and a distinct pinned ELF")


def stage(context, inputs, source, receipt, read_json, file_sha):
    guard = inputs.get("ordinary_guard")
    if guard is None:
        if source is not None or receipt is not None:
            raise ValueError("Unexpected ordinary Guard material")
        return {}
    if any(p is None or p.is_symlink() or not p.is_file() for p in (source, receipt)):
        raise ValueError("Missing regular ordinary Guard or build receipt")
    raw = receipt.read_bytes()
    if hashlib.sha256(raw).hexdigest() != guard["build_receipt_sha256"]:
        raise ValueError("Guard build receipt digest differs")
    proof = read_json(raw)
    expected = {"path": str(source.resolve()), "sha256": guard["elf_sha256"], "bytes": source.stat().st_size}
    if (not isinstance(proof, dict) or proof.get("status") != "PASS_B3_AUTOSCALING_ELF_CANDIDATES"
            or proof.get("architecture") != "linux/amd64"
            or proof.get("runtime_base") != inputs["guest_autoscaling_source"]
            or proof.get("source_commit") != guard["source_commit"]
            or proof.get("elf", {}).get("dsga-resource-guard") != expected):
        raise ValueError("Guard build provenance differs")
    staged = context / "ordinary-guard"
    shutil.copyfile(source, staged)
    if file_sha(staged) != guard["elf_sha256"]:
        raise ValueError("Staged Guard bytes differ")
    return {"ORDINARY_GUARD_SHA256": guard["elf_sha256"],
            "BASE_GUARD_SHA256": guard["base_elf_sha256"],
            "LFC_SHA256": LOCK[str(inputs["postgres_major"])]["lfc_sha256"]}


def verify_system(system, inputs, size):
    """Restore just the original Guard fields before comparing the entire System3 document."""
    lock = LOCK[str(inputs["postgres_major"])]
    if system["kernel"]["profile_id"] != PROFILE:
        raise ValueError("Expected ordinary metadata kernel")
    guard, = [item for item in system["files"] if item["path"] == GUARD]
    clock, = [item for item in system["files"] if item["path"] == CLOCK]
    if (guard["sha256"] != inputs["ordinary_guard"]["elf_sha256"] or guard["bytes"] != size
            or clock["sha256"] != "6fb61adcfb9123338e0a4fc3c0d604a491dc2d310a1e4134f017c8faf7388f59"):
        raise ValueError("Ordinary Guard or managed clock drift")
    original = dict(guard, bytes=lock["guard_bytes"], sha256=inputs["ordinary_guard"]["base_elf_sha256"])
    restored = dict(system, files=[original if f is guard else f for f in system["files"]])
    if hashlib.sha256(json.dumps(restored, sort_keys=True).encode()).hexdigest() != lock["system_canonical_sha256"]:
        raise ValueError("Unexpected System3 change outside the ordinary Guard")
