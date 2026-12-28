import argparse
import hashlib
import json
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import pack_normal_guest as packer


class PackNormalGuestTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.input_path = self.root / "inputs.json"
        self.inputs = {
            "postgres_major": 17,
            "base_image": "127.0.0.1:5001/neon/pg17-base@sha256:" + "1" * 64,
            "disk_tools_image": "registry.example/neon/disk-tools@sha256:" + "2" * 64,
            "kernel_image": "registry.example/neon/kernel@sha256:" + "3" * 64,
            "builder_sha256": "4" * 64,
            "kernel_sha256": "5" * 64,
            "postgres_elf_sha256": "6" * 64,
            "neon_source": "7" * 40,
            "guest_autoscaling_source": "8" * 40,
        }

    def write_inputs(self, **overrides):
        self.input_path.write_text(json.dumps(self.inputs | overrides))

    def test_accepts_both_postgres_majors_with_independent_pins(self):
        for major in (17, 18):
            self.write_inputs(postgres_major=major)
            self.assertEqual(packer.read_inputs(self.input_path), self.inputs | {"postgres_major": major})

    def test_rejects_moving_or_missing_content_pins(self):
        for changes in (
            {"base_image": "registry.example/neon/pg17-base:latest"},
            {"base_image": "registry.example/neon/pg17-base@sha256:" + "0" * 64},
            {"base_image": "https://registry.example/neon/pg17-base@sha256:" + "1" * 64},
            {"kernel_image": "registry.example/neon/kernel@sha256:" + "1" * 63},
            {"postgres_elf_sha256": "0" * 64},
            {"guest_autoscaling_source": "main"},
            {"postgres_major": "17"},
            {"postgres_major": 16},
            {"runtime_elf_sha256": {"compute_ctl": "a" * 64}},
            {"runtime_elf_sha256": None},
        ):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                self.write_inputs(**changes)
                packer.read_inputs(self.input_path)

    def test_rejects_ambiguous_input_document(self):
        self.input_path.write_text(json.dumps(self.inputs)[:-1] + ', "postgres_major": 18}')
        with self.assertRaisesRegex(ValueError, "Duplicate JSON key postgres_major"):
            packer.read_inputs(self.input_path)

    def test_modified_builder_cannot_publish_an_output(self):
        self.write_inputs()
        builder = self.root / "vm-builder"
        builder.write_bytes(b"modified builder")
        output = self.root / "output"
        args = argparse.Namespace(inputs=self.input_path, tag="registry.example/neon/guest:test",
                                  vm_builder=builder, output=output)
        with self.assertRaisesRegex(ValueError, "Builder bytes differ"):
            packer.pack(args)
        self.assertFalse(output.exists())

    def test_disk_stage_refuses_initialized_or_linked_postgres_data(self):
        dockerfile = Path(packer.__file__).with_name("normal-guest-disk.Dockerfile")
        lines = dockerfile.read_text().splitlines()
        start = next(index for index, line in enumerate(lines) if "| sha256sum -c -" in line)
        stop = next(index for index, line in enumerate(lines) if "mkdir /out;" in line)
        guard = "\n".join(line.removesuffix("\\") for line in lines[start + 1:stop])
        version = self.root / "PG_VERSION"
        guard = guard.replace("/rootdisk/var/db/postgres/compute/PG_VERSION", shlex.quote(str(version)))

        def check():
            return subprocess.run(["/bin/sh", "-eu", "-c", guard], capture_output=True)

        self.assertEqual(check().returncode, 0)
        version.write_text("17\n")
        self.assertNotEqual(check().returncode, 0)
        version.unlink()
        version.symlink_to(self.root / "missing")
        self.assertNotEqual(check().returncode, 0)

    def base_provenance_fixture(self):
        repository = self.inputs["base_image"].split("@")[0]
        postgres = "a" * 40
        ordinary = "b" * 64
        config_digest = "sha256:" + "c" * 64
        manifest = json.dumps({"schemaVersion": 2, "config": {"digest": config_digest}}).encode()
        reference = repository + "@sha256:" + hashlib.sha256(manifest).hexdigest()
        labels = {
            "org.opencontainers.image.revision": self.inputs["neon_source"],
            "io.neon.guest.autoscaling.source": self.inputs["guest_autoscaling_source"],
            "io.neon.pg.major": str(self.inputs["postgres_major"]),
            "io.neon.pg.source": postgres,
            "io.neon.ordinary.package-lock.sha256": ordinary,
        }
        image = {"os": "linux", "architecture": "amd64", "config": {"Labels": labels}}
        return self.inputs | {"base_image": reference}, postgres, ordinary, manifest, config_digest, image

    def base_sources(self, major=17):
        registry = packer.release.LOCK["registry"]
        return {"compute": registry + "/compute-node-v" + str(major) + "@sha256:" + "a" * 64,
                "daemon": registry + "/neonvm-daemon@sha256:" + "b" * 64,
                "carrier": registry + "/carrier-" + str(major) + "@sha256:" + "c" * 64}

    def compact_inputs(self, major=17):
        return self.inputs | {
            "postgres_major": major,
            "guest_autoscaling_source": packer.release.LOCK["autoscaling_commit"],
            "base_sources": self.base_sources(major),
            "runtime_elf_sha256": {"compute_ctl": "d" * 64, "neonvmd": "e" * 64,
                                   "dsga_resource_guard": "f" * 64},
            "physical_kernel": {"profile_id": "neon-linux-6.12.26-dsga-compact-fixed-v2",
                                "kernel_release": "6.12.26-neon-dsga-compact-fixed-v2",
                                "kernel_artifact_sha256": self.inputs["kernel_sha256"],
                                "kernel_config_sha256": "3" * 64, "kernel_notes_sha256": "4" * 64},
        }

    def test_compact_both_majors_require_independent_sources(self):
        for major in (17, 18):
            inputs = self.compact_inputs(major)
            self.write_inputs(**inputs)
            parsed = packer.read_inputs(self.input_path)
            self.assertEqual(parsed, inputs)
            self.assertEqual(packer.compact_profile(parsed), inputs["physical_kernel"]["profile_id"])
            for name in ("base_sources", "runtime_elf_sha256"):
                with self.subTest(major=major, missing=name), self.assertRaisesRegex(ValueError, "Compact"):
                    self.write_inputs(**{k: v for k, v in inputs.items() if k != name})
                    packer.read_inputs(self.input_path)

    def test_compact_refuses_mixed_builds(self):
        inputs = self.compact_inputs()
        for change in ({"guest_autoscaling_source": "2" * 40}, {"ordinary_guard": {}},
                       {"base_sources": self.base_sources(18)}, {"kernel_sha256": "6" * 64},
                       {"runtime_elf_sha256": {"compute_ctl": "a" * 64}}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.write_inputs(**(inputs | change))
                packer.read_inputs(self.input_path)

    def test_compact_rejects_malformed_bindings(self):
        inputs = self.compact_inputs()
        kernel = inputs["physical_kernel"]
        for change in ({"kernel_notes_sha256": "0" * 64}, {"kernel_config_sha256": None},
                       {"profile_id": "normal"}, {"profile_id": kernel["profile_id"] + " --other"},
                       {"kernel_release": ""}, {"extra": "unused"}):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "Compact"):
                packer.compact_profile(inputs | {"physical_kernel": kernel | change})
        for bad in (None, [], {k: v for k, v in kernel.items() if k != "kernel_notes_sha256"}):
            with self.subTest(missing=bad), self.assertRaisesRegex(ValueError, "Compact"):
                packer.compact_profile(inputs | {"physical_kernel": bad})

    def test_compact_kernel_matches_every_readback_field(self):
        inputs = self.compact_inputs()
        kernel = inputs["physical_kernel"]
        root = {"physical_kernel": kernel.copy()}
        self.assertEqual(packer.check_kernel_readback(inputs, root),
                         root | {"physical_kernel_profile": kernel["profile_id"]})
        for key in kernel:
            with self.subTest(field=key), self.assertRaisesRegex(ValueError, "readback"):
                packer.check_kernel_readback(inputs, {"physical_kernel": kernel | {key: "changed"}})
        with self.assertRaisesRegex(ValueError, "readback"):
            packer.check_kernel_readback(inputs, {})
        with self.assertRaisesRegex(ValueError, "readback"):
            packer.check_kernel_readback(self.inputs, root)
        self.assertEqual(packer.check_kernel_readback(self.inputs, {}), {})

    def test_compact_build_and_readback_select_the_same_kernel(self):
        inputs = self.compact_inputs()
        profile = inputs["physical_kernel"]["profile_id"]
        self.assertEqual(packer.kernel_arguments(self.inputs, "private"), ({}, []))
        self.assertEqual(packer.kernel_arguments(inputs, "private"),
                         ({"PHYSICAL_KERNEL_PROFILE": profile}, ["--physical-kernel-profile", profile]))

    def test_compact_cannot_take_an_ordinary_release_tag(self):
        self.write_inputs(**self.compact_inputs())
        args = argparse.Namespace(inputs=self.input_path, tag="registry.example/neon/guest:0.2.0-dsga.1234.2.amd64")
        with self.assertRaisesRegex(ValueError, "ordinary release tag"):
            packer.pack(args)

    def test_compact_retained_system_must_bind_exact_kernel(self):
        kernel = self.compact_inputs()["physical_kernel"]
        native = self.root / "native-build.json"
        native.write_bytes(b"{}")
        system = self.root / "dsga-normal-system-source.json"
        for label, contents in (("same", kernel), ("other", kernel | {"kernel_config_sha256": "a" * 64})):
            target = self.root / label
            target.mkdir()
            system.write_text(json.dumps({"kernel": contents}))
            receipt = {"native_birth_manifest_sha256": packer.file_sha(native),
                       "system_manifest_sha256": packer.file_sha(system), "physical_kernel": kernel}
            if label == "same":
                packer.retain_root_bindings(self.root, target, receipt)
                self.assertEqual((target / system.name).read_bytes(), system.read_bytes())
            else:
                with self.assertRaisesRegex(ValueError, "System3 kernel"):
                    packer.retain_root_bindings(self.root, target, receipt)

    def test_base_sources_input_shape_and_version(self):
        # 原内部输入仍可读取。显式提供来源时不得混入另一主版本、tag 或缺失的摘要。
        for major in (17, 18):
            sources = self.base_sources(major)
            self.write_inputs(postgres_major=major, base_sources=sources)
            self.assertEqual(packer.read_inputs(self.input_path)["base_sources"], sources)
            for bad in [None, [], {}, dict(sources, unknown=""), dict(sources, daemon=sources["compute"]),
                        dict(sources, compute=self.base_sources(35 - major)["compute"]),
                        dict(sources, carrier=sources["carrier"].split("@")[0] + ":latest"),
                        dict(sources, carrier=sources["compute"]),
                        dict(sources, carrier=sources["carrier"][:-64] + sources["compute"][-64:]),
                        dict(sources, daemon=sources["daemon"][:-64] + sources["compute"][-64:]),
                        dict(sources, carrier=sources["carrier"] + "\n"),
                        dict(sources, daemon=sources["daemon"][:-64] + "0" * 64)]:
                with self.subTest(major=major, bad=bad):
                    self.write_inputs(postgres_major=major, base_sources=bad)
                    with self.assertRaises(ValueError):
                        packer.read_inputs(self.input_path)

    def test_base_sources_carrier_name_matches_oci_components(self):
        sources = self.base_sources()
        for name in ("carrier--17", "carrier__17", "carrier-17.4"):
            candidate = sources | {"carrier": sources["carrier"].replace("carrier-17", name)}
            self.write_inputs(base_sources=candidate)
            self.assertEqual(packer.read_inputs(self.input_path)["base_sources"], candidate)

    def test_base_sources_preserved_in_config_readback(self):
        inputs, postgres, ordinary, manifest, _, image = self.base_provenance_fixture()
        sources = self.base_sources()
        inputs["base_sources"] = sources
        labels = image["config"]["Labels"]
        labels.update({"io.neon.guest." + k: v for k, v in sources.items()})
        with patch.object(packer.subprocess, "check_output", side_effect=[manifest, json.dumps(image).encode()]):
            proof = packer.verify_base_provenance(inputs, postgres, ordinary)
        self.assertEqual(proof["labels"], labels)
        for role in sources:
            key = "io.neon.guest." + role
            for change in ("missing", "other"):
                with self.subTest(role=role, change=change):
                    altered = dict(labels)
                    if change == "missing":
                        altered.pop(key)
                    else:
                        altered[key] = sources[role][:-64] + "e" * 64
                    wrong = image | {"config": {"Labels": altered}}
                    with patch.object(packer.subprocess, "check_output", side_effect=[manifest, json.dumps(wrong).encode()]):
                        with self.assertRaisesRegex(ValueError, "source labels differ"):
                            packer.verify_base_provenance(inputs, postgres, ordinary)

    def test_base_manifest_binds_provenance_to_amd64_configuration(self):
        inputs, postgres, ordinary, manifest, config_digest, image = self.base_provenance_fixture()
        with patch.object(packer.subprocess, "check_output", side_effect=[manifest, json.dumps(image).encode()]):
            proof = packer.verify_base_provenance(inputs, postgres, ordinary)
        self.assertEqual(proof["platform_image"], inputs["base_image"])
        self.assertEqual(proof["config_digest"], config_digest)
        self.assertEqual(proof["labels"], image["config"]["Labels"])

    def test_base_index_requires_one_matching_platform_content(self):
        inputs, postgres, ordinary, manifest, _, image = self.base_provenance_fixture()
        member = inputs["base_image"].split("@")[1]
        repository = inputs["base_image"].split("@")[0]
        matching = {"digest": member, "platform": {"os": "linux", "architecture": "amd64"}}
        arm = {"digest": "sha256:" + "d" * 64, "platform": {"os": "linux", "architecture": "arm64"}}
        for descriptors, accepted in (([arm, matching], True), ([matching, matching], False), ([arm], False)):
            with self.subTest(descriptors=descriptors):
                index = json.dumps({"schemaVersion": 2, "manifests": descriptors}).encode()
                root = repository + "@sha256:" + hashlib.sha256(index).hexdigest()
                index_inputs = inputs | {"base_image": root}
                with patch.object(packer.subprocess, "check_output", side_effect=[index, manifest, json.dumps(image).encode()]) as inspect:
                    if accepted:
                        proof = packer.verify_base_provenance(index_inputs, postgres, ordinary)
                        self.assertEqual(proof["base_image"], root)
                        self.assertEqual(proof["platform_image"], inputs["base_image"])
                    else:
                        with self.assertRaisesRegex(ValueError, "one immutable linux/amd64"):
                            packer.verify_base_provenance(index_inputs, postgres, ordinary)
                        self.assertEqual(inspect.call_count, 1)

    def test_base_provenance_rejects_changed_manifest_and_mislabeled_inputs(self):
        inputs, postgres, ordinary, manifest, _, image = self.base_provenance_fixture()
        with patch.object(packer.subprocess, "check_output", return_value=manifest + b" ") as inspect:
            with self.assertRaisesRegex(ValueError, "manifest bytes differ"):
                packer.verify_base_provenance(inputs, postgres, ordinary)
            self.assertEqual(inspect.call_count, 1)
        for key in image["config"]["Labels"]:
            with self.subTest(label=key):
                labels = image["config"]["Labels"] | {key: "old-or-different"}
                stale = image | {"config": {"Labels": labels}}
                with patch.object(packer.subprocess, "check_output", side_effect=[manifest, json.dumps(stale).encode()]):
                    with self.assertRaisesRegex(ValueError, "source labels differ"):
                        packer.verify_base_provenance(inputs, postgres, ordinary)

    def test_release_retains_local_evidence_and_rejects_incomplete_inputs(self):
        # 仅执行独立的本地留存片段，不构建、不登录、不推送。测试原输入移出后链接仍有效。
        release_script = Path(packer.__file__).with_name("build-normal-guest-release.sh").read_text()
        begin = release_script.index('evidence="$stage/publish/evidence"')
        script = release_script[begin:release_script.index('mv -T -- "$stage/publish"', begin)]
        expected = ("base.oci.tar", "base-sources.json", "base-metadata.json", "base-registry-after.json",
                    "guest-registry-after.json", "assembly/assembly-inputs.json", "assembly/base-provenance.json",
                    "assembly/assembly-receipt.json", "assembly/ordinary-input-readback.json",
                    "assembly/normal-readback.json", "assembly/oci-metadata.json", "assembly/native-build.json",
                    "assembly/dsga-normal-system-source.json", "assembly/guest.oci.tar")
        for case in ("complete", "missing", "empty", "symlink"):
            with self.subTest(case=case):
                stage = self.root / ("pending " + case)
                (stage / "publish").mkdir(parents=True)
                (stage / "assembly").mkdir()
                for name in expected:
                    (stage / name).write_bytes(name.encode())
                source = stage / "assembly/native-build.json"
                if case == "missing":
                    source.unlink()
                if case == "empty":
                    source.write_bytes(b"")
                if case == "symlink":
                    source.unlink()
                    source.symlink_to(stage / "base-sources.json")
                result = subprocess.run(["bash", "--noprofile", "--norc", "-eu", "-c",
                                         'stage="$1"\n' + script, "retain", str(stage)], capture_output=True)
                target = stage / "publish/evidence"
                if case != "complete":
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse((target / "SHA256SUMS").exists())
                    continue
                self.assertEqual(result.returncode, 0)
                self.assertEqual({p.name for p in target.iterdir()},
                                 {Path(s).name for s in expected} | {"SHA256SUMS"})
                for name in expected:
                    original = stage / name
                    saved = target / original.name
                    self.assertTrue(saved.samefile(original))
                    original.unlink()
                    self.assertEqual(saved.read_bytes(), name.encode())
                subprocess.run(["sha256sum", "--check", "--strict", "--quiet", "SHA256SUMS"],
                               cwd=target, check=True)

    def test_failed_assembly_keeps_each_private_attempt(self):
        output = self.root / "assembly"
        retained = []
        for error in (ValueError("readback mismatch"), KeyboardInterrupt(), SystemExit(42)):
            with self.subTest(error=type(error).__name__), self.assertRaises(type(error)) as raised:
                with packer.assembly_workspace(output) as (scratch, candidate):
                    (scratch / "disk").mkdir()
                    (scratch / "disk/disk.qcow2").write_bytes(b"disk")
                    (candidate / "guest.oci.tar").write_bytes(b"incomplete")
                    raise error
            self.assertIs(raised.exception, error)
            self.assertFalse(output.exists())
            self.assertNotIn(scratch, retained)
            self.assertEqual(scratch.stat().st_mode & 0o777, 0o700)
            retained.append(scratch)
        with packer.assembly_workspace(output) as (_, candidate):
            (candidate / "guest.oci.tar").write_bytes(b"checked")
        for scratch in retained:
            self.assertEqual((scratch / "disk/disk.qcow2").read_bytes(), b"disk")
            self.assertEqual((scratch / "candidate/guest.oci.tar").read_bytes(), b"incomplete")

    def test_checked_assembly_moves_once_and_refuses_conflicts(self):
        output = self.root / "assembly"
        with packer.assembly_workspace(output) as (scratch, candidate):
            (scratch / "disk.qcow2").write_bytes(b"disk")
            (scratch / "builder-input-readback.json").write_bytes(b"private")
            archive = candidate / "guest.oci.tar"
            archive.write_bytes(b"checked")
            inode = archive.stat().st_ino
            self.assertFalse(output.exists())
        self.assertEqual(list(self.root.iterdir()), [output])
        self.assertEqual(list(output.iterdir()), [output / archive.name])
        self.assertEqual((output / archive.name).stat().st_ino, inode)
        link = self.root / "link"
        link.symlink_to(self.root / "unused")
        for conflict in (output, link):
            with self.subTest(conflict=conflict.name), self.assertRaises(FileExistsError):
                with packer.assembly_workspace(conflict):
                    self.fail("must stop before staging")
        late = self.root / "late"
        with self.assertRaises(FileExistsError):
            with packer.assembly_workspace(late) as (scratch, candidate):
                (candidate / "guest.oci.tar").write_bytes(b"unpublished")
                late.mkdir()
        self.assertEqual(list(late.iterdir()), [])
        self.assertEqual((candidate / "guest.oci.tar").read_bytes(), b"unpublished")

    def release_attempt(self, output, mode):
        # 只使用实际目录准备、EXIT 和最终移交段。构建、推送和 docker 操作均不进入测试。
        source = Path(packer.__file__).with_name("build-normal-guest-release.sh").read_text()
        setup = source[source.index('[[ ! -e "$output"'):source.index('python3 - "$artifacts"')]
        publish = source[source.index('mv -T -- "$stage/publish"'):]
        script = """set -Eeuo pipefail
output=$1
artifacts=. autoscaling=. ordinary=.
""" + setup + """
printf private > "$stage/inputs.json"
mkdir -m 0700 -- "$stage/publish"
mkdir -m 0700 -- "$stage/publish/evidence"
printf original > "$stage/publish/evidence/guest.oci.tar"
printf base > "$stage/publish/normal-guest-base-v17.json"
printf guest > "$stage/publish/vm-compute-node-v17.json"
case "$2" in fail) exit 39 ;; early) exit 0 ;; esac
""" + publish
        return subprocess.run(["bash", "--noprofile", "--norc", "-c", script, "stage", str(output), mode],
                              cwd=self.root, capture_output=True)

    def test_release_attempt_avoids_public_globs_and_requires_publication(self):
        for mode in ("complete", "fail", "early"):
            with self.subTest(mode=mode):
                parent = self.root / ("output " + mode)
                output = parent / "normal-v17"
                result = self.release_attempt(output, mode)
                self.assertEqual(result.returncode, {"complete": 0, "fail": 39, "early": 1}[mode])
                visible = list(parent.glob("normal-*/*.json")) + list(parent.glob("*.json"))
                if mode == "complete":
                    self.assertEqual(list(parent.iterdir()), [output])
                    self.assertEqual({p.name for p in visible},
                                     {"normal-guest-base-v17.json", "vm-compute-node-v17.json"})
                    self.assertEqual((output / "evidence/guest.oci.tar").read_bytes(), b"original")
                else:
                    self.assertEqual(visible, [])
                    pending = parent / ".normal-v17.pending"
                    self.assertEqual(list(parent.iterdir()), [pending])
                    self.assertEqual(pending.stat().st_mode & 0o777, 0o700)
                    self.assertEqual((pending / "inputs.json").read_bytes(), b"private")
                    self.assertEqual((pending / "publish/evidence/guest.oci.tar").read_bytes(), b"original")
                    self.assertNotEqual(self.release_attempt(output, "complete").returncode, 0)
                    self.assertFalse(output.exists())

    def test_release_attempt_refuses_old_pending_and_dangling_links(self):
        for name in ("normal-v17.pending", ".normal-v17.pending", "normal-v17"):
            for linked in (False, True):
                with self.subTest(name=name, linked=linked):
                    parent = self.root / (name + str(linked))
                    parent.mkdir()
                    conflict = parent / name
                    if linked:
                        conflict.symlink_to(parent / "absent")
                    else:
                        conflict.mkdir()
                        (conflict / "prior").write_bytes(b"retain")
                    result = self.release_attempt(parent / "normal-v17", "complete")
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(list(parent.iterdir()), [conflict])
                    if linked:
                        self.assertTrue(conflict.is_symlink())
                    else:
                        self.assertEqual((conflict / "prior").read_bytes(), b"retain")

    def test_root_bindings_exact_bytes_and_no_overwrite(self):
        disk, stage = self.root / "disk", self.root / "stage"
        disk.mkdir()
        stage.mkdir()
        native, system = b'{"native":1}', b'{"system":3}\n'
        (disk / "native-build.json").write_bytes(native)
        (disk / "dsga-normal-system-source.json").write_bytes(system)
        receipt = {"native_birth_manifest_sha256": hashlib.sha256(native).hexdigest(),
                   "system_manifest_sha256": hashlib.sha256(system).hexdigest()}
        packer.retain_root_bindings(disk, stage, receipt)
        self.assertEqual((stage / "native-build.json").read_bytes(), native)
        self.assertEqual((stage / "dsga-normal-system-source.json").read_bytes(), system)
        with self.assertRaises(FileExistsError):
            packer.retain_root_bindings(disk, stage, receipt)

    def test_root_bindings_reject_swaps_links_and_newlines(self):
        native, system = b'{"native":1}', b'{"system":3}\n'
        receipt = {"native_birth_manifest_sha256": hashlib.sha256(native).hexdigest(),
                   "system_manifest_sha256": hashlib.sha256(system).hexdigest()}
        for case in ("swap", "link", "changed", "missing", "empty"):
            with self.subTest(case=case):
                disk, stage = self.root / ("disk-" + case), self.root / ("stage-" + case)
                disk.mkdir()
                stage.mkdir()
                source = disk / "native-build.json"
                other = disk / "dsga-normal-system-source.json"
                source.write_bytes(system if case == "swap" else native)
                if case == "link":
                    target = disk / "other"
                    target.write_bytes(system)
                    other.symlink_to(target)
                elif case != "missing":
                    other.write_bytes({"swap": native, "changed": system.rstrip(), "empty": b""}[case])
                with self.assertRaises(ValueError):
                    packer.retain_root_bindings(disk, stage, receipt)

    def test_assembly_receipt_is_bound_to_final_oci_and_root(self):
        inputs = self.inputs
        digest = "sha256:" + "a" * 64
        pinned = {"architecture": "linux/amd64", "build_plan_sha256": "b" * 64,
                  "ordinary_package_lock_sha256": "c" * 64}
        disk_sha = "d" * 64
        oci = {"image_digest": digest, "platform_manifest_digest": digest,
               "config_digest": "sha256:" + "e" * 64,
               "architecture": pinned["architecture"], "rootfs_diff_ids": [digest],
               "assets": {"disk.qcow2": [{"material": {"sha256": disk_sha}}],
                          "vmlinuz": [{"material": {"sha256": inputs["kernel_sha256"]}}]}}
        root = {"kind": "normal-guest-root-readback", "protocol_version": 1,
                "architecture": pinned["architecture"], "system_profile": "neon-dsga-normal-system-source-v3",
                "build_plan_sha256": pinned["build_plan_sha256"], "base_image_sha256": "1" * 64,
                "postgres_major": 17, "postgres_elf_sha256": inputs["postgres_elf_sha256"],
                "system_manifest_sha256": "f" * 64, "native_birth_manifest_sha256": "9" * 64}
        readback = {"kind": "normal-guest-oci-readback", "protocol_version": 1,
                    "builder_sha256": inputs["builder_sha256"], "oci": oci, "root": root}
        documents = {"normal-readback.json": readback, "assembly-inputs.json": inputs, "base-provenance.json": {},
                     "oci-metadata.json": {"containerimage.digest": digest},
                     "ordinary-input-readback.json": {"package_lock_sha256": pinned["ordinary_package_lock_sha256"]}}
        for name, doc in documents.items():
            (self.root / name).write_text(json.dumps(doc))
        (self.root / "guest.oci.tar").write_bytes(b"archive fixture")
        args = (self.root, "registry.example/neon/guest:test", inputs, pinned, "a" * 40, "b" * 40, disk_sha)
        proof = packer.assembly_receipt(*args)
        self.assertEqual(proof["image"], args[1] + "@" + digest)
        self.assertEqual(proof["compute_source"], inputs["neon_source"])
        self.assertEqual(proof["files_sha256"]["guest.oci.tar"], packer.file_sha(self.root / "guest.oci.tar"))
        for scope, key, invalid in ((oci, "image_digest", "sha256:" + "7" * 64),
                                    (root, "postgres_major", 18),
                                    (root, "build_plan_sha256", "0" * 64)):
            with self.subTest(key=key), patch.dict(scope, {key: invalid}):
                (self.root / "normal-readback.json").write_text(json.dumps(readback))
                with self.assertRaisesRegex(ValueError, "Independent normal Guest"):
                    packer.assembly_receipt(*args)
        runtime = {"compute_ctl": "a" * 64, "neonvmd": "b" * 64, "dsga_resource_guard": "c" * 64}
        self.write_inputs(runtime_elf_sha256=runtime)
        self.assertEqual(packer.read_inputs(self.input_path)["runtime_elf_sha256"], runtime)
        args = (*args[:2], inputs | {"runtime_elf_sha256": runtime}, *args[3:])
        root["runtime_elf_sha256"] = runtime
        (self.root / "normal-readback.json").write_text(json.dumps(readback))
        self.assertEqual(packer.assembly_receipt(*args)["runtime_elf_sha256"], runtime)
        execution = packer.release.execution_identity("0.2.0-dsga.1234.2.amd64")
        self.assertEqual(packer.assembly_receipt(*args, execution=execution)["execution"], execution)
        self.assertNotIn("execution", packer.assembly_receipt(*args))
        root["runtime_elf_sha256"] = runtime | {"dsga_resource_guard": "f" * 64}
        (self.root / "normal-readback.json").write_text(json.dumps(readback))
        with self.assertRaisesRegex(ValueError, "runtime ELF readback differs"):
            packer.assembly_receipt(*args)
