from copy import deepcopy
from hashlib import sha256
import json
import os
import subprocess
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import ordinary_guard as ordinary
import pack_normal_guest as pack


class OrdinaryGuardTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.elf = self.root / "guard"
        self.elf.write_bytes(b"candidate")
        self.proof = self.root / "build.json"
        self.inputs = self.candidate(17)

    def candidate(self, major):
        inputs = deepcopy(ordinary.LOCK[str(major)]["inputs"])
        digest = pack.file_sha(self.elf)
        proof = {"status": "PASS_B3_AUTOSCALING_ELF_CANDIDATES", "architecture": "linux/amd64",
                 "runtime_base": inputs["guest_autoscaling_source"], "source_commit": "c" * 40,
                 "elf": {"dsga-resource-guard": {"path": str(self.elf.resolve()), "sha256": digest,
                                                 "bytes": self.elf.stat().st_size}}}
        self.proof.write_text(json.dumps(proof))
        runtime = inputs["runtime_elf_sha256"]
        inputs["ordinary_guard"] = {"source_commit": proof["source_commit"], "elf_sha256": digest,
                                    "base_elf_sha256": runtime["dsga_resource_guard"],
                                    "build_receipt_sha256": pack.file_sha(self.proof)}
        runtime["dsga_resource_guard"] = digest
        return inputs

    def read(self, inputs):
        path = self.root / "inputs.json"
        path.write_text(json.dumps(inputs))
        return pack.read_inputs(path)

    def stage(self, inputs):
        return ordinary.stage(self.root, inputs, self.elf, self.proof, pack.read_json, pack.file_sha)

    def test_legacy_and_replacement_both_majors(self):
        for major in (17, 18):
            lock = ordinary.LOCK[str(major)]
            old = self.read(lock["inputs"])
            self.assertEqual(ordinary.stage(self.root, old, None, None, pack.read_json, pack.file_sha), {})
            with self.assertRaises(ValueError):
                self.stage(old)
            accepted = self.read(self.candidate(major))
            args = self.stage(accepted)
            self.assertEqual(args["LFC_SHA256"], lock["lfc_sha256"])
            self.assertEqual(args["BASE_GUARD_SHA256"], old["runtime_elf_sha256"]["dsga_resource_guard"])
            self.assertEqual(pack.file_sha(self.root / "ordinary-guard"), args["ORDINARY_GUARD_SHA256"])

    def test_reject_unrelated_or_ambiguous_original(self):
        for field, value in (("array_helper_sha256", "d" * 64), ("physical_kernel", {}),
                             ("resource_guard_replacement", {}), ("ordinary_guard", None),
                             ("base_image", ordinary.LOCK["18"]["inputs"]["base_image"]),
                             ("kernel_sha256", "a" * 64), ("neon_source", "f" * 40),
                             ("guest_autoscaling_source", "f" * 40), ("postgres_major", 18)):
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.read(dict(self.inputs, **{field: value}))
        for field in ("source_commit", "elf_sha256", "base_elf_sha256", "build_receipt_sha256"):
            changed = deepcopy(self.inputs)
            changed["ordinary_guard"][field] = "0" * 64
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.read(changed)

    def test_reject_stale_receipt_and_elf(self):
        for field in ("architecture", "runtime_base", "source_commit", "status"):
            doc = json.loads(self.proof.read_bytes())
            doc[field] = "stale"
            self.proof.write_text(json.dumps(doc))
            with self.assertRaises(ValueError):
                self.stage(self.inputs)
            self.inputs["ordinary_guard"]["build_receipt_sha256"] = pack.file_sha(self.proof)
            with self.assertRaises(ValueError):
                self.stage(self.inputs)
            self.inputs = self.candidate(17)
        self.elf.write_bytes(b"Candidate")
        with self.assertRaises(ValueError):
            self.stage(self.inputs)

    def test_system_accepts_only_guard_delta(self):
        system = {"kernel": {"profile_id": ordinary.PROFILE},
                  "files": [{"path": ordinary.GUARD, "sha256": self.inputs["ordinary_guard"]["base_elf_sha256"],
                             "bytes": ordinary.LOCK["17"]["guard_bytes"]},
                            {"path": ordinary.CLOCK, "sha256": "6fb61adcfb9123338e0a4fc3c0d604a491dc2d310a1e4134f017c8faf7388f59"}]}
        old = "a8d67e06d682b723ff6346918a1b5935f6d8e62454482f0a0a47e3ad38b01470"
        system["files"].append({"path": ordinary.BROKER, "bytes": 702, "sha256": old})
        digest = sha256(json.dumps(system, sort_keys=True).encode()).hexdigest()
        with patch.dict(ordinary.LOCK["17"], system_canonical_sha256=digest):
            with self.assertRaises(ValueError):
                ordinary.verify_system(system, self.inputs, 9)
            system["files"][0].update(sha256=pack.file_sha(self.elf), bytes=9)
            with self.assertRaisesRegex(ValueError, "Role broker"):
                ordinary.verify_system(system, self.inputs, 9)
            system["files"][2]["sha256"] = sha256(ordinary.broker_bytes(pack.file_sha(self.elf))).hexdigest()
            ordinary.verify_system(system, self.inputs, 9)
            for change in ({"kernel": {"profile_id": "huge"}}, {"extra": True},
                           {"files": system["files"] * 2},
                           {"files": [system["files"][0], {"path": ordinary.CLOCK, "sha256": "a" * 64}]}):
                with self.assertRaises(ValueError):
                    ordinary.verify_system(dict(system, **change), self.inputs, 9)

    @unittest.skipUnless(os.geteuid() == 0, "disk build validates root ownership")
    def test_disk_stage_checks_lfc_and_original_before_replacement(self):
        dockerfile = Path(pack.__file__).with_name("normal-guest-disk.Dockerfile").read_text()
        start = dockerfile.index('    if [ -n "$ORDINARY_GUARD_SHA256')
        end = dockerfile.index("    /input/vm-builder --system-mode", start)
        script = dockerfile[start:end].replace("\\\n", " ").replace("/rootdisk", str(self.root))
        script = script.replace("/guest-build-input", str(self.root))
        target = self.root / ordinary.GUARD[1:]
        lfc = self.root / "usr/local/lib/neon.so"
        target.parent.mkdir(parents=True)
        lfc.parent.mkdir(parents=True)
        src = self.root / "ordinary-guard"
        src.write_bytes(b"new")
        lfc.write_bytes(b"fixed")
        target.write_bytes(b"old")
        target.chmod(0o4755)
        env = dict(os.environ, BASE_GUARD_SHA256=pack.file_sha(target),
                   ORDINARY_GUARD_SHA256=pack.file_sha(src), LFC_SHA256=pack.file_sha(lfc))
        for field in ("BASE_GUARD_SHA256", "LFC_SHA256", "ORDINARY_GUARD_SHA256"):
            result = subprocess.run(["/bin/sh", "-eu", "-c", script], capture_output=True,
                                    env=dict(env, **{field: "1" * 64}))
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(target.read_bytes(), b"old")
        subprocess.run(["/bin/sh", "-eu", "-c", script], env=env, capture_output=True, check=True)
        self.assertEqual(target.read_bytes(), b"new")
        self.assertEqual(target.stat().st_mode & 0o7777, 0o4755)


    def test_broker_declaration_keeps_fixed_authority_and_build_plan(self):
        digest = "c7cf59f2163c60df4365b2e4e0ecaa676017e112bc4a3a783b737ad0485f968d"
        self.assertEqual(sha256(ordinary.broker_bytes(digest)).hexdigest(),
                         "e8b488829177291d8250859f94561f6db9728b207c9b61d6ed82159858df725e")
