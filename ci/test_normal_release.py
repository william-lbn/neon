"""合成制品只验证发行拒错合同，不声称真实OCI/KVM验收。"""
import copy
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

import normal_release as normal
import release
import test_release


class GuestBaseTests(unittest.TestCase):
    def test_vector_preserves_collector_policy(self):
        policy = b"sources:\n  slow:\n    scrape_interval_secs: 17\n"
        self.assertEqual(normal.ordinary_vector_config(b"---\ndata_dir: /tmp\n" + policy),
                         b"---\ndata_dir: /run/neon-ordinary/logs\n" + policy)

    def test_vector_rejects_unknown_or_ambiguous_input(self):
        header = b"data_dir: /tmp\n"
        for bad in (b"", b"data_dir: /var/tmp\n", header * 2, header + b"data_dir: /var/log\n", header + b"\0\n"):
            with self.subTest(template=bad), self.assertRaises(ValueError):
                normal.ordinary_vector_config(bad)

    def test_vector_is_bound_before_base_export(self):
        root = Path(__file__).resolve().parent
        script = (root / "build-normal-guest-release.sh").read_text()
        rule = 'cat-file blob "$auto:vm-builder/files/vector.yaml"'
        self.assertLess(script.index(rule), script.index("normal_release.ordinary_vector_config"))
        self.assertLess(script.index("normal_release.ordinary_vector_config"), script.index("--file ci/normal-guest-base.Dockerfile"))
        recipe = (root / "normal-guest-base.Dockerfile").read_text()
        install = "COPY --chown=0:0 --chmod=0644 vector.yaml /neonvm/config/vector.yaml"
        self.assertEqual(recipe.count(install), 1)
        self.assertLess(recipe.index('test ! -L "$metrics"'), recipe.index(install))

    def test_base_clock_comes_from_locked_builder(self):
        root = Path(__file__).resolve().parent
        script = (root / "build-normal-guest-release.sh").read_text()
        recipe = (root / "normal-guest-base.Dockerfile").read_text()
        for text, tokens in (
            (script, (
                'auto=$(jq -er .guest_autoscaling_source "$stage/inputs.json")',
                '[[ "$(git -C "$autoscaling" --no-replace-objects rev-parse HEAD)" == "$auto" ]]',
                'cat-file blob "$auto:vm-builder/files/normal-split/chrony.conf" > "$stage/base-context/chrony.conf"',
                'sha256sum "$stage/base-context/chrony.conf"',
                '6fb61adcfb9123338e0a4fc3c0d604a491dc2d310a1e4134f017c8faf7388f59',
                'docker buildx build', 'AUTOSCALING_SOURCE=$auto',
                '--file ci/normal-guest-base.Dockerfile', 'dest=$stage/base.oci.tar" "$stage/base-context"',
            )),
            (recipe, (
                'for dir in /neonvm /neonvm/config;', 'test -d "$dir"; test ! -L "$dir";',
                'clock=/neonvm/config/chrony.conf', 'test ! -L "$clock"', 'test -f "$clock"',
                'COPY --chown=0:0 --chmod=0644 chrony.conf /neonvm/config/chrony.conf', 'LABEL org.opencontainers.image.revision=',
            )),
        ):
            positions = [text.index(token) for token in tokens]
            self.assertEqual(positions, sorted(positions))
        self.assertEqual([line for line in recipe.splitlines() if line.startswith("COPY ") and "chrony" in line],
                         ["COPY --chown=0:0 --chmod=0644 chrony.conf /neonvm/config/chrony.conf"])

    def test_guest_root_init_uses_kernel_busybox(self):
        text = Path(__file__).with_name("normal-guest-oci.Dockerfile").read_text()
        steps = [line for line in text.splitlines() if line and not line.startswith(("#", " "))]
        expected = ["ARG BOOT_KERNEL_IMAGE", "FROM ${BOOT_KERNEL_IMAGE} AS kernel-tools", "FROM kernel-tools", "USER 0:0"]
        for command in ("sh", "mv", "chown", "sysctl"):
            expected.append("COPY --from=kernel-tools --chown=0:0 --chmod=0555 /bin/cp /bin/" + command)
        self.assertEqual(steps[:len(expected)], expected)
        self.assertEqual([line for line in steps[len(expected):] if not line.startswith(("ARG ", "LABEL "))],
                         ["COPY --chown=0:0 --chmod=0644 disk.qcow2 /disk.qcow2"])

    def _carrier_gate(self, major, digest, name="libpq.so.5", replaced=0, target=None):
        # Exercise the exact guard before unlink, using only shell builtins and this source file.
        import subprocess
        recipe = Path(__file__).with_name("normal-guest-base.Dockerfile").read_text()
        start = recipe.index('test "$name" = libpq.so.5;')
        stop = recipe.index('replaced=1;', start) + len("replaced=1;")
        clause = recipe[start:stop].replace("\\\n", "")
        self.assertNotIn("rm ", clause)
        self.assertNotIn("$(", clause)
        guard = 'POSTGRES_MAJOR=$1; CARRIER_IMAGE=$2; name=$3; replaced=$4; link=$5; '
        args = ["/bin/sh", "-eu", "-c", guard + clause, "carrier-test", str(major),
                "carrier@sha256:" + digest, name, str(replaced), str(target or Path(__file__))]
        return subprocess.run(args, check=False, timeout=5, env={"PATH": ""}, capture_output=True).returncode

    def test_libpq_permitted_only_on_its_own_carrier(self):
        p17 = "a66ce8936bc3b9e50f7360e10f6c8a1a6c55b92e0e6ad2dc6184d61d5b639fd3"
        p18 = "7e1eacf587249fe2f651bfa8be0409384324af46e97f43241ff72108e0c01a48"
        for major, allowed, foreign in ((17, p17, p18), (18, p18, p17)):
            self.assertEqual(self._carrier_gate(major, allowed), 0)
            self.assertEqual(self._carrier_gate(major, foreign), 1)
            self.assertEqual(self._carrier_gate(major, "0" * 64), 1)

    def test_libpq_rejects_more_collisions_or_nonfiles(self):
        for major, digest in ((17, "a66ce8936bc3b9e50f7360e10f6c8a1a6c55b92e0e6ad2dc6184d61d5b639fd3"),
                              (18, "7e1eacf587249fe2f651bfa8be0409384324af46e97f43241ff72108e0c01a48")):
            for name in ("libpq.so", "libother.so.5", "libpq.so.5.1"):
                self.assertEqual(self._carrier_gate(major, digest, name=name), 1)
            self.assertEqual(self._carrier_gate(major, digest, replaced=1), 1)
            self.assertEqual(self._carrier_gate(major, digest, target=Path(__file__).parent), 1)
            self.assertEqual(self._carrier_gate(major, digest, target=Path(__file__) / "absent"), 1)

    def test_guest_base_preserves_core_copies_and_checks_first_hit(self):
        root = Path(__file__).resolve().parent
        recipe = (root / "normal-guest-base.Dockerfile").read_text()
        source = "/usr/lib/x86_64-linux-gnu/neon-pg${POSTGRES_MAJOR}-core/"
        install = f"COPY --chown=0:0 --from=compute {source} {source}"
        self.assertEqual(recipe.count(install), 1)
        self.assertIn('case "$POSTGRES_MAJOR" in 17|18)', recipe)
        self.assertIn('"$sys/neon-pg17-core" "$sys/neon-pg18-core"', recipe)
        self.assertIn('test "$name" = libpq.so.5; test -f "$link"; test "$replaced" = 0', recipe)
        self.assertIn('test "${src%/*}" = /usr/local/lib', recipe)
        order = [recipe.index(token) for token in (
            '/usr/local/ /usr/local/', install, 'test ! -L "$copy"', '"$bb" cmp "$src" "$core/$name"',
            '"$bb" ln -s "$core/$name" "$link"', 'for dir in "$early" "$sys" /lib /usr/lib',
            'test "$hit" = "$core/$name"', 'test -f "$core/libpq.so.5"', 'LABEL org.opencontainers.image.revision=',
        )]
        self.assertEqual(order, sorted(order))
        for major in ("17", "18"):
            self.assertIn("neon-pg" + major + "-core/", source.replace("${POSTGRES_MAJOR}", major))
        self.assertNotIn("COPY --from=compute /usr/lib/ /usr/lib/", recipe)


class NormalReleaseTests(unittest.TestCase):
    def setUp(self):
        self.base = test_release.ReleaseContractTests()
        self.base.setUp()
        self.images, self.lock = self.base.images, self.base.lock
        self.package_path = Path(__file__).resolve().parents[1] / "compute/normal-ordinary-package-lock-amd64.json"
        self.package_raw = self.package_path.read_bytes()
        self.package = json.loads(self.package_raw)
        self.assertEqual((len(self.package["inputs"]), len(self.package["files"])), (31, 74))
        self.system = {}
        self.native = {}
        self.runtime = {"compute_ctl": "1" * 64, "neonvmd": "2" * 64, "dsga_resource_guard": "3" * 64}
        self.images["neonvm-daemon"]["runtime_elf_sha256"] = {k: self.runtime[k] for k in ("neonvmd", "dsga_resource_guard")}
        self.images["vm-builder"]["builder_sha256"] = "4" * 64
        for index, name in enumerate(sorted(normal.EXTRA_IMAGES), 100):
            original = self.images["vm-kernel" if name == "vm-kernel-normal" else "compute-node-v17"]
            self.images[name] = {**copy.deepcopy(original), "name": name,
                                "image": f"{self.lock['registry']}/{name}:{self.base.tag}", "digest": "sha256:" + f"{index:064x}"}
        self.base.capabilities["image_digests"]["vm-kernel-normal"] = self.images["vm-kernel-normal"]["digest"]
        self.base.capabilities["normal_kernel"] = {
            "image": release.image_reference(self.images["vm-kernel-normal"]), "artifact_sha256": "5" * 64,
            "config_sha256": "6" * 64, "notes_sha256": "7" * 64, "profile": "normal-build-fixture",
            "release": "fixture-release", "normal_metadata_guard": True, "normal_qualification": False,
        }
        for version in sorted(normal.VERSIONS):
            compute = self.images["compute-node-" + version]
            compute.update(postgres_source=self.lock["postgres"][version], postgres_elf_sha256="8" * 64,
                           runtime_elf_sha256={"compute_ctl": self.runtime["compute_ctl"]})
            self.images["normal-guest-base-" + version]["base_sources"] = {
                "carrier": self.lock["registry"] + "/carrier-" + version + "@sha256:" + "c" * 64,
                "daemon": normal.immutable_reference(self.images["neonvm-daemon"]),
                "compute": normal.immutable_reference(compute),
            }
            item = self.images["vm-compute-node-" + version]
            item["guest_disk"]["system_mode"] = normal.MODE
            item["guest_disk"]["normal_guest"] = self.bundle(version)

    def bundle(self, version):
        item = self.images["vm-compute-node-" + version]
        pinned = self.lock["normal_guest_inputs"]
        base_ref = normal.immutable_reference(self.images["normal-guest-base-" + version])
        sources = self.images["normal-guest-base-" + version]["base_sources"]
        inputs = {"base_sources": sources, "base_image": base_ref, "disk_tools_image": normal.immutable_reference(self.images["neonvm-runner"]),
                  "kernel_image": normal.immutable_reference(self.images["vm-kernel-normal"]),
                  "neon_source": self.base.neon, "guest_autoscaling_source": self.lock["autoscaling_commit"],
                  "postgres_major": int(version[1:]), "postgres_elf_sha256": "8" * 64,
                  "builder_sha256": "4" * 64, "kernel_sha256": "5" * 64, "runtime_elf_sha256": self.runtime}
        # 使用独立读取的原锁构造合成回执。输入大小是测试值，系统另含一个非普通包文件。
        files = [{"path": f["path"], "sha256": f["sha256"], "bytes": int(f["bytes"])}
                 for f in self.package["files"]]
        files.append({"path": "/fixture", "sha256": "e" * 64, "bytes": 11})
        self.system[version] = json.dumps({
            "protocol_version": 3, "profile_id": "neon-dsga-normal-system-source-v3",
            "declared_image_sha256": base_ref.rsplit(":", 1)[1], "files": files,
        }).encode()
        self.native[version] = json.dumps({"fixture": version}).encode() + b"\n"
        native_sha = hashlib.sha256(self.native[version]).hexdigest()
        system_sha = hashlib.sha256(self.system[version]).hexdigest()
        docs = {"assembly-inputs.json": inputs,
                "base-provenance.json": {"base_image": base_ref, "platform_image": base_ref,
                    "config_digest": "sha256:" + "9" * 64, "labels": {
                        **normal.base_labels(sources),
                        "org.opencontainers.image.revision": self.base.neon,
                        "io.neon.guest.autoscaling.source": self.lock["autoscaling_commit"],
                        "io.neon.pg.major": version[1:], "io.neon.pg.source": self.lock["postgres"][version],
                        "io.neon.ordinary.package-lock.sha256": pinned["ordinary_package_lock_sha256"]}},
                "ordinary-input-readback.json": {"kind": "normal-ordinary-input-readback", "protocol_version": 1,
                    "package_lock_sha256": pinned["ordinary_package_lock_sha256"], "derived_file_count": len(self.package["files"]),
                    "inputs": [{"path": path, "sha256": pin, "bytes": index + 1}
                               for index, (path, pin) in enumerate(sorted(self.package["inputs"].items()))]},
                "oci-metadata.json": {"containerimage.digest": item["digest"]},
                "normal-readback.json": {"kind": "normal-guest-oci-readback", "protocol_version": 1, "builder_sha256": "4" * 64,
                    "oci": {"image_digest": item["digest"], "architecture": "linux/amd64", "platform_manifest_digest": item["digest"],
                            "config_digest": "sha256:" + "a" * 64, "rootfs_diff_ids": ["sha256:" + "b" * 64],
                            "assets": {name: [{"layer_digest": "sha256:" + "b" * 64, "material": {"sha256": value, "size": 100}}]
                                       for name, value in (("disk.qcow2", item["guest_disk"]["sha256"]), ("vmlinuz", "5" * 64))}},
                    "root": {"kind": "normal-guest-root-readback", "protocol_version": 1, "architecture": "linux/amd64",
                             "system_profile": "neon-dsga-normal-system-source-v3", "build_plan_sha256": pinned["build_plan_sha256"],
                             "base_image_sha256": base_ref.rsplit(":", 1)[1], "postgres_major": int(version[1:]),
                             "postgres_elf_sha256": "8" * 64, "runtime_elf_sha256": self.runtime,
                             "system_manifest_sha256": system_sha, "native_birth_manifest_sha256": native_sha}}}
        raw = {name: json.dumps(value) for name, value in docs.items()}
        archive_sha = hashlib.sha256(b"synthetic archive fixture").hexdigest()
        receipt = {"kind": "normal-guest-assembly", "protocol_version": 1, "build_mode": normal.MODE,
                   "image": release.image_reference(item), "architecture": "linux/amd64", "execution": self.base.execution,
                   "packaging_source": self.base.neon, "compute_source": self.base.neon,
                   "guest_autoscaling_source": self.lock["autoscaling_commit"], "postgres_source": self.lock["postgres"][version],
                   "postgres_major": int(version[1:]), "disk_sha256": item["guest_disk"]["sha256"], "kernel_sha256": "5" * 64,
                   "system_manifest_sha256": system_sha, "native_birth_manifest_sha256": native_sha, "runtime_elf_sha256": self.runtime,
                   "files_sha256": {**{name: hashlib.sha256(value.encode()).hexdigest() for name, value in raw.items()}, "guest.oci.tar": archive_sha}}
        return {"assembly_json": json.dumps(receipt), "documents": raw, "archive_sha256": archive_sha}

    def proof(self, version="v18"):
        return self.images["vm-compute-node-" + version]["guest_disk"]["normal_guest"]

    def mutate(self, filename, callback, version="v18"):
        proof = self.proof(version)
        if filename == "assembly-receipt.json":
            value = json.loads(proof["assembly_json"])
            callback(value)
            proof["assembly_json"] = json.dumps(value)
        else:
            value = json.loads(proof["documents"][filename])
            callback(value)
            raw = json.dumps(value)
            proof["documents"][filename] = raw
            self.mutate("assembly-receipt.json", lambda receipt: receipt["files_sha256"].update({filename: hashlib.sha256(raw.encode()).hexdigest()}), version)

    def test_ordinary_release_rejects_compact_even_after_rehash(self):
        disk = self.images["vm-compute-node-v18"]["guest_disk"]
        original = copy.deepcopy(self.proof())
        for filename, mutate in (
            ("assembly-receipt.json", lambda doc: doc.update(physical_kernel_profile="compact")),
            ("assembly-inputs.json", lambda doc: doc.update(physical_kernel={})),
            ("normal-readback.json", lambda doc: doc["root"].update(physical_kernel={})),
        ):
            disk["normal_guest"] = copy.deepcopy(original)
            self.mutate(filename, mutate)
            with self.subTest(filename=filename), self.assertRaisesRegex(ValueError, "explicit physical kernel"):
                self.base.manifest()

    def test_ordinary_lock_requires_the_original_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            candidate = Path(tmp) / "package.json"
            candidate.write_bytes(self.package_raw + b"\n")
            with mock.patch.object(normal, "_PACKAGE_LOCK", candidate):
                with self.assertRaisesRegex(ValueError, "pinned bytes"):
                    self.base.manifest()
                candidate.unlink()
                candidate.symlink_to(self.package_path)
                with self.assertRaises(ValueError):
                    self.base.manifest()

    def test_ordinary_input_inventory_tracks_every_locked_path_in_builder_order(self):
        operations = [
            lambda d: d.update(derived_file_count=73),
            lambda d: d.update(derived_file_count=74.0),
            lambda d: d["inputs"].pop(),
            lambda d: d["inputs"].append(d["inputs"][0]),
            lambda d: d["inputs"].reverse(),
            lambda d: d["inputs"][0].update(d["inputs"][1]),
            lambda d: d["inputs"][-1].update(path="apk/other.apk"),
            lambda d: d["inputs"][15].update(sha256="a" * 64),
            lambda d: d["inputs"][0].update(bytes=True),
            lambda d: d["inputs"][0].update(bytes=0),
            lambda d: d["inputs"][0].update(bytes=(256 << 20) + 1),
            lambda d: d["inputs"][0].update(extra=False),
            lambda d: d.update(extra=False),
        ]
        for version in ("v17", "v18"):
            proof = self.proof(version)
            for number, change in enumerate(operations):
                with self.subTest(version=version, case=number):
                    original = copy.deepcopy(proof)
                    self.mutate("ordinary-input-readback.json", change, version)
                    with self.assertRaisesRegex(ValueError, "ordinary"):
                        self.base.manifest()
                    proof.update(original)

    def test_ordinary_sizes_must_agree_between_the_two_actual_majors(self):
        for version in ("v17", "v18"):
            self.mutate("ordinary-input-readback.json", lambda d: d["inputs"][-1].update(bytes=782), version)
            if version == "v17":
                with self.assertRaisesRegex(ValueError, "ordinary observations"):
                    self.base.manifest()
        self.base.manifest()

    def test_ordinary_system_matches_the_real_file_inventory_and_source_hash(self):
        for version in ("v17", "v18"):
            receipt, docs = normal.unpack(self.proof(version))
            raw = self.system[version]
            normal._ordinary_system(raw, receipt, docs)
            with self.assertRaisesRegex(ValueError, "manifest digest"):
                normal._ordinary_system(raw + b" ", receipt, docs)
            for name, change in [
                ("missing", lambda items: items.pop(0)),
                ("duplicate", lambda items: items.append(items[0])),
                ("path", lambda items: items[40].update(path="/other")),
                ("sha256", lambda items: items[73].update(sha256="a" * 64)),
                ("bytes", lambda items: items[0].update(bytes=str(items[0]["bytes"]))),
                ("size", lambda items: items[3].update(bytes=1)),
            ]:
                with self.subTest(version=version, case=name):
                    # 同步改动两份摘要，保证失败来自逐项核对，而非只检查最外层摘要。
                    system = json.loads(raw)
                    change(system["files"])
                    altered = json.dumps(system).encode()
                    digest = hashlib.sha256(altered).hexdigest()
                    receipt["system_manifest_sha256"] = digest
                    docs["normal-readback.json"]["root"]["system_manifest_sha256"] = digest
                    with self.assertRaisesRegex(ValueError, "ordinary (derived|system file)"):
                        normal._ordinary_system(altered, receipt, docs)

    def _ci_pair(self, root):
        # 与两个实际生产者分开构造最小索引；不调用待测函数反算期望。
        paths = {}
        for version in ("v17", "v18"):
            directory = root / "images" / f"images-vm-compute-{version}-attempt2"
            if version == "v17":
                directory /= "normal-v17"
            directory.mkdir(parents=True)
            digests = {}
            for name in ("normal-guest-base-" + version, "vm-compute-node-" + version):
                raw = (json.dumps(self.images[name], indent=2) + "\n").encode()
                (directory / (name + ".json")).write_bytes(raw)
                digests[name + ".json"] = hashlib.sha256(raw).hexdigest()
            base = self.images["normal-guest-base-" + version]
            vm = self.images["vm-compute-node-" + version]
            proof = self.proof(version)
            receipt = json.loads(proof["assembly_json"])
            files = {name: hashlib.sha256(raw.encode()).hexdigest() for name, raw in proof["documents"].items()}
            sources = (json.dumps(base["base_sources"], sort_keys=True) + "\n").encode()
            files.update({
                "guest.oci.tar": proof["archive_sha256"],
                "assembly-receipt.json": hashlib.sha256(proof["assembly_json"].encode()).hexdigest(),
                "native-build.json": receipt["native_birth_manifest_sha256"],
                "dsga-normal-system-source.json": receipt["system_manifest_sha256"],
                "base-registry-after.json": base["digest"][7:], "guest-registry-after.json": vm["digest"][7:],
                "base-sources.json": hashlib.sha256(sources).hexdigest(),
                "base-metadata.json": "9" * 64, "base.oci.tar": "8" * 64,
            })
            self.assertEqual(len(files), 14)
            index = dict(schema="normal-guest-hashes-v1", source=self.base.neon, pg=version,
                         run="123456", attempt="2", sums="7" * 64, files=files, records=digests)
            path = root / "normal-guest-hashes" / f"normal-guest-hashes-{version}-attempt2" / "index.json"
            path.parent.mkdir(parents=True)
            path.write_text(json.dumps(index, sort_keys=True, separators=(",", ":")) + "\n")
            paths[version] = path
        return paths

    def test_guest_intent_is_independent_of_both_disk_declarations(self):
        legacy = test_release.ReleaseContractTests()
        legacy.setUp()
        manifest = legacy.manifest()
        normal.verify_guest_intent(manifest, False, None)
        for wrong in (True, None, 0, "false"):
            with self.subTest(wrong=wrong), self.assertRaisesRegex(ValueError, "requested mode"):
                normal.verify_guest_intent(manifest, wrong, None)
        with self.assertRaisesRegex(ValueError, "requested mode"):
            normal.verify_guest_intent(self.base.manifest(), False, None)

    def test_guest_intent_requires_the_exact_dual_attempt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths = self._ci_pair(root)
            manifest = self.base.manifest()
            normal.verify_guest_intent(manifest, True, root)
            for version, path in paths.items():
                raw = path.read_bytes()
                path.unlink()
                with self.assertRaises(ValueError):
                    normal.verify_guest_intent(manifest, True, root)
                path.symlink_to(paths["v18" if version == "v17" else "v17"])
                with self.assertRaises(ValueError):
                    normal.verify_guest_intent(manifest, True, root)
                path.unlink()
                for key, value in (("pg", "v16"), ("attempt", "1"), ("run", "999"),
                                   ("source", "a" * 40), ("sums", "0" * 64), ("unknown", False)):
                    with self.subTest(version=version, key=key):
                        altered = json.loads(raw)
                        altered[key] = value
                        path.write_text(json.dumps(altered, sort_keys=True, separators=(",", ":")) + "\n")
                        with self.assertRaises(ValueError):
                            normal.verify_guest_intent(manifest, True, root)
                path.write_bytes(raw)
            paths["v17"].write_bytes(paths["v18"].read_bytes())
            with self.assertRaises(ValueError):
                normal.verify_guest_intent(manifest, True, root)

    def test_guest_indexes_bind_the_actual_records_and_readbacks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths = self._ci_pair(root)
            manifest = self.base.manifest()
            for version, path in paths.items():
                raw = path.read_bytes()
                for section in ("records", "files"):
                    for name in json.loads(raw)[section]:
                        with self.subTest(pg=version, section=section, name=name):
                            changed = json.loads(raw)
                            if name in ("base-metadata.json", "base.oci.tar"):
                                del changed[section][name]
                            else:
                                changed[section][name] = "5" * 64
                            path.write_text(json.dumps(changed, sort_keys=True, separators=(",", ":")) + "\n")
                            with self.assertRaises(ValueError):
                                normal.verify_guest_intent(manifest, True, root)
                path.write_bytes(raw)
                directory = root / "images" / f"images-vm-compute-{version}-attempt2"
                record, = directory.rglob("vm-compute-node-*.json")
                original = record.read_bytes()
                record.write_bytes(original + b"\n")
                with self.assertRaisesRegex(ValueError, "record bytes"):
                    normal.verify_guest_intent(manifest, True, root)
                record.write_bytes(original)
                # 索引和记录一同改变仍须与已经核过的发行清单一致。
                altered = json.loads(original)
                altered["source_commit"] = "a" * 40
                altered = json.dumps(altered).encode()
                record.write_bytes(altered)
                changed = json.loads(raw)
                changed["records"][record.name] = hashlib.sha256(altered).hexdigest()
                path.write_text(json.dumps(changed, sort_keys=True, separators=(",", ":")) + "\n")
                with self.assertRaisesRegex(ValueError, "verified manifest"):
                    normal.verify_guest_intent(manifest, True, root)
                record.write_bytes(original)
                path.write_bytes(raw)

    def test_normal_intent_and_witnesses_reach_both_release_boundaries(self):
        workflows = Path(__file__).resolve().parents[1] / ".github/workflows"
        dispatcher = (workflows / "dsga-release.yml").read_text()
        validate = dispatcher.split("\n  validate:\n", 1)[1].split("\n  helm:", 1)[0]
        self.assertIn("      normal_guest: ${{ inputs.normal_guest }}\n", validate)
        publication = dispatcher.split("\n  publish:\n", 1)[1]
        check = (workflows / "_validate-dsga.yml").read_text()
        self.assertIn("      normal_guest:\n        type: boolean\n        required: true", check)
        for step in (check, publication):
            self.assertIn("EXPECTED_NORMAL: ${{ toJSON(inputs.normal_guest) }}", step)
            self.assertIn('--expected-normal-guest "$EXPECTED_NORMAL" --guest-evidence-root artifacts', step)
            self.assertIn("pattern: normal-guest-hashes-*-attempt${{ github.run_attempt }}", step)
            self.assertIn("path: artifacts/normal-guest-hashes", step)
        self.assertIn("pattern: images-vm-compute-*-attempt${{ github.run_attempt }}", publication)
        self.assertLess(publication.index("--expected-normal-guest"), publication.index("gh release create"))

    def test_base_sources_per_major_and_each_proof(self):
        # 即使旧摘要同时在文档和外层文件表被重算，也要比对本轮独立基底回执。
        for version in ("v17", "v18"):
            record = self.images["normal-guest-base-" + version]
            source = record["base_sources"]
            disk = self.images["vm-compute-node-" + version]["guest_disk"]
            original = copy.deepcopy(self.proof(version))
            for role in ("carrier", "compute", "daemon"):
                stale = source[role][:-64] + "f" * 64
                for stage in ("inputs", "labels", "record", "missing"):
                    with self.subTest(version=version, role=role, stage=stage):
                        if stage == "inputs":
                            self.mutate("assembly-inputs.json", lambda d: d["base_sources"].update({role: stale}), version)
                        elif stage == "labels":
                            self.mutate("base-provenance.json",
                                        lambda d: d["labels"].update({"io.neon.guest." + role: stale}), version)
                        elif stage == "record":
                            record["base_sources"] = source | {role: stale}
                        else:
                            self.mutate("base-provenance.json", lambda d: d["labels"].pop("io.neon.guest." + role), version)
                        with self.assertRaises(ValueError):
                            self.base.manifest()
                        disk["normal_guest"] = copy.deepcopy(original)
                        record["base_sources"] = source

    def test_base_sources_must_match_independent_runtime(self):
        # 输入、标签和基底声明一致仍不充分，必须回到独立运行镜像的原始 digest。
        for role in ("compute", "daemon"):
            with self.subTest(role=role):
                base = self.images["normal-guest-base-v18"]["base_sources"]
                saved = base[role]
                original = copy.deepcopy(self.proof())
                base[role] = saved[:-64] + "e" * 64
                self.mutate("assembly-inputs.json", lambda d: d.update(base_sources=base))
                self.mutate("base-provenance.json",
                            lambda d: d["labels"].update({"io.neon.guest." + role: base[role]}))
                with self.assertRaisesRegex(ValueError, "same-run Compute/Daemon"):
                    self.base.manifest()
                base[role] = saved
                self.images["vm-compute-node-v18"]["guest_disk"]["normal_guest"] = original

    def test_base_sources_cannot_promote_guard_only_candidate(self):
        for name in ("assembly-inputs.json", "assembly-receipt.json"):
            original = copy.deepcopy(self.proof())
            self.mutate(name, lambda doc: doc.update(ordinary_guard={}))
            with self.assertRaisesRegex(ValueError, "ordinary Guard candidate"):
                self.base.manifest()
            self.images["vm-compute-node-v18"]["guest_disk"]["normal_guest"] = original

    def test_base_sources_duplicate_key_on_reloading_record(self):
        # 重新读取时也必须拒绝同名字段，不能按最后一项替换已固定输入。
        with tempfile.TemporaryDirectory() as directory:
            original = self.images["normal-guest-base-v17"]
            raw = json.dumps(original, sort_keys=True)
            damaged = raw.replace('"base_sources":', '"base_sources": {}, "base_sources":', 1)
            self.assertNotEqual(damaged, raw)
            (Path(directory) / "base.json").write_text(damaged)
            with self.assertRaisesRegex(ValueError, "duplicate"):
                release.load_images(directory)

    def test_base_sources_cli_requires_original_inputs(self):
        environment = {"GITHUB_REPOSITORY": "william-lbn/neon", "GITHUB_RUN_ID": "123456", "GITHUB_RUN_ATTEMPT": "2"}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            materials = root / "base-sources.json"
            output = root / "output.json"
            item = self.images["normal-guest-base-v17"]
            argv = ["release.py", "record", "--name", item["name"], "--image", item["image"],
                    "--digest", item["digest"], "--output", str(output), "--arch", "amd64"]
            with mock.patch.object(sys, "argv", argv), mock.patch.dict(os.environ, environment), \
                    mock.patch.object(release, "LOCK", self.lock), \
                    mock.patch.object(release.subprocess, "check_output", return_value=self.base.neon):
                with self.assertRaises(ValueError):
                    release.main()
                self.assertFalse(output.exists())
                argv.extend(["--normal-base-sources", str(materials)])
                for wrong in ['{"compute":1,"compute":2}', '{}',
                              json.dumps(self.images["normal-guest-base-v18"]["base_sources"])]:
                    materials.write_text(wrong)
                    with self.assertRaises(ValueError):
                        release.main()
                    self.assertFalse(output.exists())
                materials.write_text(json.dumps(item["base_sources"]))
                release.main()
                self.assertEqual(json.loads(output.read_text()), item)

    def test_complete_pair_is_schema_three_and_keeps_qualification_closed(self):
        output = self.base.manifest()
        self.assertEqual(output["schema_version"], 3)
        self.assertEqual(output["vm_system_mode"], "mixed")
        self.assertEqual(output["vm_system_modes"], {v: normal.MODE if v in normal.VERSIONS else "legacy" for v in self.lock["postgres"]})
        self.assertFalse(output["qualification"]["production_ready"])
        self.assertFalse(output["qualification"]["physical_memory_release_qualified"])
        # 原生gate不同工具链的ELF不会替代正式compute镜像的独立提取值。
        self.assertNotEqual(self.base.native["v18"]["postgres_binary_sha256"], self.images["compute-node-v18"]["postgres_elf_sha256"])

    def test_half_pair_extra_inventory_and_lower_version_cannot_claim_normal(self):
        original = copy.deepcopy(self.images)
        mutations = [lambda: self.images["vm-compute-node-v18"]["guest_disk"].update(system_mode="legacy"),
                     lambda: self.images.pop("normal-guest-base-v17"), lambda: self.images.pop("vm-kernel-normal"),
                     lambda: self.images["vm-compute-node-v16"]["guest_disk"].update(system_mode=normal.MODE)]
        for change in mutations:
            with self.subTest(change=change):
                change()
                with self.assertRaises(ValueError): self.base.manifest()
                self.images.clear(); self.images.update(copy.deepcopy(original))

    def test_assembly_source_attempt_major_and_manifest_digest_drift(self):
        original = copy.deepcopy(self.proof())
        changes = {"execution": {**self.base.execution, "run_attempt": "1"}, "packaging_source": "a" * 40,
                   "compute_source": "a" * 40, "guest_autoscaling_source": "a" * 40, "postgres_source": "a" * 40,
                   "postgres_major": 17, "system_manifest_sha256": "0" * 64, "native_birth_manifest_sha256": "f" * 64}
        for key, value in changes.items():
            with self.subTest(field=key):
                self.mutate("assembly-receipt.json", lambda receipt: receipt.update({key: value}))
                with self.assertRaises(ValueError): self.base.manifest()
                self.images["vm-compute-node-v18"]["guest_disk"]["normal_guest"] = copy.deepcopy(original)

    def test_changed_original_bytes_or_archive_are_rejected(self):
        proof = self.proof()
        proof["documents"]["normal-readback.json"] += " "
        with self.assertRaisesRegex(ValueError, "document digest"): self.base.manifest()
        proof["documents"]["normal-readback.json"] = proof["documents"]["normal-readback.json"][:-1]
        proof["archive_sha256"] = "f" * 64
        with self.assertRaisesRegex(ValueError, "archive digest"): self.base.manifest()

    def test_independent_runtime_digests_are_required_and_all_three_are_checked(self):
        original = copy.deepcopy(self.proof())
        for name in self.runtime:
            with self.subTest(binary=name):
                self.mutate("normal-readback.json", lambda doc: doc["root"]["runtime_elf_sha256"].update({name: "f" * 64}))
                with self.assertRaisesRegex(ValueError, "final root"): self.base.manifest()
                self.images["vm-compute-node-v18"]["guest_disk"]["normal_guest"] = copy.deepcopy(original)
        self.images["compute-node-v18"].pop("runtime_elf_sha256")
        with self.assertRaisesRegex(ValueError, "independent Compute"): self.base.manifest()

    def test_same_run_compute_pg_and_builder_elf_are_original_sources(self):
        for name, field, value in [("compute-node-v18", "postgres_elf_sha256", "f" * 64),
                                   ("compute-node-v18", "postgres_source", "f" * 40),
                                   ("vm-builder", "builder_sha256", "f" * 64)]:
            with self.subTest(field=field):
                old = self.images[name][field]
                self.images[name][field] = value
                with self.assertRaises(ValueError): self.base.manifest()
                self.images[name][field] = old

    def test_same_source_base_kernel_tools_must_be_exact_same_run_oci(self):
        original = copy.deepcopy(self.proof())
        for field in ("base_image", "kernel_image", "disk_tools_image"):
            with self.subTest(field=field):
                self.mutate("assembly-inputs.json", lambda doc: doc.update({field: doc[field].rsplit(":", 1)[0] + ":" + "f" * 64}))
                with self.assertRaisesRegex(ValueError, "assembly inputs"): self.base.manifest()
                self.images["vm-compute-node-v18"]["guest_disk"]["normal_guest"] = copy.deepcopy(original)

    def test_build_plan_package_lock_base_source_and_final_visible_layer_are_bound(self):
        original = copy.deepcopy(self.proof())
        changes = [("normal-readback.json", lambda d: d["root"].update(build_plan_sha256="f" * 64)),
                   ("ordinary-input-readback.json", lambda d: d.update(package_lock_sha256="f" * 64)),
                   ("base-provenance.json", lambda d: d["labels"].update({"io.neon.pg.source": "f" * 40})),
                   ("normal-readback.json", lambda d: d["oci"]["assets"]["disk.qcow2"].append({"layer_digest": "sha256:" + "f" * 64, "material": None}))]
        for filename, change in changes:
            with self.subTest(filename=filename):
                self.mutate(filename, change)
                with self.assertRaises(ValueError): self.base.manifest()
                self.images["vm-compute-node-v18"]["guest_disk"]["normal_guest"] = copy.deepcopy(original)

    def test_actual_normal_kernel_is_independent_of_default_kernel(self):
        original = copy.deepcopy(self.base.capabilities["normal_kernel"])
        for field, value in [("artifact_sha256", "f" * 64), ("config_sha256", "0" * 64),
                             ("image", release.image_reference(self.images["vm-kernel"])), ("normal_metadata_guard", 1),
                             ("normal_qualification", True), ("release", "")]:
            with self.subTest(field=field):
                self.base.capabilities["normal_kernel"][field] = value
                with self.assertRaises(ValueError): self.base.manifest()
                self.base.capabilities["normal_kernel"] = copy.deepcopy(original)

    def test_private_pack_retains_verified_root_bindings(self):
        import argparse
        import pack_normal_guest as packer

        # 只替代外部工具，走真实的装配、独立回执校验、目录交接和原件复读。
        cases = (("v17", None), ("v18", None),
                 ("v17", "native-build.json"), ("v18", "dsga-normal-system-source.json"))
        for version, changed in cases:
            with self.subTest(version=version, changed=changed), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                docs = {k: json.loads(v) for k, v in self.proof(version)["documents"].items()}
                inputs = docs["assembly-inputs.json"]
                if version == "v17":
                    inputs.pop("base_sources")  # 历史私有输入没有发行工作流的三项引用。
                builder = root / "vm-builder"
                builder.write_bytes(b"fixture builder")
                inputs["builder_sha256"] = packer.file_sha(builder)
                args = argparse.Namespace(inputs=root / "inputs.json", output=root / "assembly",
                                          tag="registry.example/neon/guest:private", vm_builder=builder,
                                          autoscaling_source=root, ordinary_source_root=root,
                                          ordinary_guard=None, ordinary_guard_build_receipt=None, buildx_builder="test")
                args.inputs.write_text(json.dumps(inputs))
                for name in self.package["inputs"]:
                    (root / name).parent.mkdir(parents=True, exist_ok=True)
                    (root / name).write_bytes(b"x")
                ordinary = json.dumps(docs["ordinary-input-readback.json"]).encode()
                originals = {"native-build.json": b'{"fixture":true}' + b"\n",
                             "dsga-normal-system-source.json": self.system[version]}
                readback = docs["normal-readback.json"]
                readback["builder_sha256"] = inputs["builder_sha256"]
                readback["root"]["native_birth_manifest_sha256"] = hashlib.sha256(originals["native-build.json"]).hexdigest()
                disk = b"fixture disk"
                readback["oci"]["assets"]["disk.qcow2"][-1]["material"]["sha256"] = hashlib.sha256(disk).hexdigest()

                def run(cmd, **kwargs):
                    if cmd[0] == "git":
                        self.assertIn("diff", cmd)
                    elif "stdout" in kwargs:
                        kwargs["stdout"].write(ordinary)
                    else:
                        self.assertIn("verify-normal-guest-oci", cmd)
                        Path(cmd[cmd.index("--output") + 1]).write_text(json.dumps(readback))

                def build(builder, dockerfile, context, destination, arguments, options):
                    dest = Path(destination.split("dest=", 1)[1])
                    if dockerfile == "normal-guest-disk.Dockerfile":
                        dest.mkdir()
                        (dest / "disk.qcow2").write_bytes(disk)
                        (dest / "ordinary-input-readback.json").write_bytes(ordinary)
                        for name, raw in originals.items():
                            (dest / name).write_bytes(raw + (b"\n" if name == changed else b""))
                    else:
                        self.assertEqual(dockerfile, "normal-guest-oci.Dockerfile")
                        dest.write_bytes(b"fixture archive")
                        Path(options[1]).write_text(json.dumps(docs["oci-metadata.json"]))

                with (mock.patch.object(packer.subprocess, "run", side_effect=run),
                      mock.patch.object(packer.subprocess, "check_output", side_effect=[
                          inputs["neon_source"], inputs["guest_autoscaling_source"]]),
                      mock.patch.object(packer, "verify_base_provenance", return_value=docs["base-provenance.json"]),
                      mock.patch.object(packer, "docker_build", side_effect=build)):
                    if changed:
                        with self.assertRaisesRegex(ValueError, "differs from independent root readback"):
                            packer.pack(args)
                        self.assertFalse(args.output.exists())
                        continue
                    packer.pack(args)
                receipt = json.loads(normal.read_bundle(args.output)["assembly_json"])
                self.assertNotIn("execution", receipt)
                self.assertNotIn("ordinary_guard", receipt)
                self.assertFalse(list(root.glob(".normal-guest-*")))
                for name, raw in originals.items():
                    self.assertEqual((args.output / name).read_bytes(), raw)

    def test_bundle_requires_original_native_birth_for_both_majors(self):
        for version, other in (("v17", "v18"), ("v18", "v17")):
            with self.subTest(version=version), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                proof = self.proof(version)
                (root / "assembly-receipt.json").write_text(proof["assembly_json"])
                for name, raw in proof["documents"].items():
                    (root / name).write_text(raw)
                (root / "guest.oci.tar").write_bytes(b"synthetic archive fixture")
                (root / "dsga-normal-system-source.json").write_bytes(self.system[version])
                native = root / "native-build.json"
                with self.assertRaisesRegex(ValueError, "regular files"):
                    normal.read_bundle(root)
                original = root / "original"
                original.write_bytes(self.native[version])
                native.symlink_to(original)
                with self.assertRaisesRegex(ValueError, "regular files"):
                    normal.read_bundle(root)
                native.unlink()
                for wrong in (b"", self.native[other], self.native[version] + b"\n"):
                    native.write_bytes(wrong)
                    with self.assertRaisesRegex(ValueError, "bounded regular file|native birth manifest digest"):
                        normal.read_bundle(root)
                native.write_bytes(self.native[version])
                self.assertEqual(normal.read_bundle(root), proof)

    def test_native_birth_rejects_one_sided_or_ambiguous_evidence(self):
        field = "native_birth_manifest_sha256"
        raw = self.native["v17"]
        receipt, docs = normal.unpack(self.proof("v17"))
        normal._native_birth(raw, receipt, docs)
        for target in (receipt, docs["normal-readback.json"]["root"]):
            original = target[field]
            target[field] = hashlib.sha256(self.native["v18"]).hexdigest()
            with self.assertRaisesRegex(ValueError, "native birth manifest digest"):
                normal._native_birth(raw, receipt, docs)
            target[field] = original
        for malformed in (b'{"x":1,"x":2}', b'{"x":NaN}', b"[]", b"{", b"\xff"):
            digest = hashlib.sha256(malformed).hexdigest()
            receipt[field] = docs["normal-readback.json"]["root"][field] = digest
            with self.assertRaises(ValueError):
                normal._native_birth(malformed, receipt, docs)

    def test_bundle_reads_original_files_and_rejects_symlink_or_partial_json(self):
        proof = self.proof()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "assembly-receipt.json").write_text(proof["assembly_json"])
            for name, raw in proof["documents"].items(): (root / name).write_text(raw)
            (root / "guest.oci.tar").write_bytes(b"synthetic archive fixture")
            (root / "dsga-normal-system-source.json").write_bytes(self.system["v18"])
            (root / "native-build.json").write_bytes(self.native["v18"])
            system = root / "dsga-normal-system-source.json"
            system.write_bytes(self.system["v17"])
            with self.assertRaisesRegex(ValueError, "manifest digest"):
                normal.read_bundle(root)
            system.write_bytes(self.system["v18"])
            self.assertEqual(normal.read_bundle(root), proof)
            (root / "normal-readback.json").unlink()
            (root / "normal-readback.json").symlink_to(root / "oci-metadata.json")
            with self.assertRaisesRegex(ValueError, "regular files"): normal.read_bundle(root)
        with self.assertRaisesRegex(ValueError, "duplicate"):
            normal.document('{"kind":1,"kind":2}')
        with self.assertRaises(ValueError): normal.document('{"kind":')
        with self.assertRaisesRegex(ValueError, "non-finite"): normal.document('{"kind":NaN}')

    def test_omitted_original_proofs_never_fall_back_to_legacy_or_claim_qualification(self):
        image_name = "vm-compute-node-v18"
        original = copy.deepcopy(self.images)
        changes = [lambda: self.images[image_name]["guest_disk"].pop("normal_guest"),
                   lambda: self.images["vm-builder"].pop("builder_sha256"),
                   lambda: self.images["compute-node-v18"].pop("postgres_elf_sha256"),
                   lambda: self.images["neonvm-daemon"].pop("runtime_elf_sha256"),
                   lambda: self.proof()["documents"].pop("ordinary-input-readback.json"),
                   lambda: self.mutate("assembly-receipt.json", lambda d: d.pop("execution")),
                   lambda: self.mutate("normal-readback.json", lambda d: d["root"].pop("native_birth_manifest_sha256"))]
        for change in changes:
            with self.subTest(change=change):
                change()
                with self.assertRaises(ValueError): self.base.manifest()
                self.images.clear(); self.images.update(copy.deepcopy(original))
        self.base.capabilities.pop("normal_kernel")
        with self.assertRaises(ValueError): self.base.manifest()

    def test_record_cli_consumes_completed_bundle_and_missing_evidence_writes_nothing(self):
        item = self.images["vm-compute-node-v18"]
        proof = self.proof()
        environment = {"GITHUB_REPOSITORY": "william-lbn/neon", "GITHUB_RUN_ID": "123456", "GITHUB_RUN_ATTEMPT": "2"}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            bundle, records = root / "bundle", root / "records"
            bundle.mkdir(); records.mkdir()
            (bundle / "assembly-receipt.json").write_text(proof["assembly_json"])
            for name, raw in proof["documents"].items(): (bundle / name).write_text(raw)
            (bundle / "guest.oci.tar").write_bytes(b"synthetic archive fixture")
            (bundle / "dsga-normal-system-source.json").write_bytes(self.system["v18"])
            for name, record in self.images.items(): (records / (name + ".json")).write_text(json.dumps(record))
            output = root / "record.json"
            argv = ["release.py", "record", "--name", item["name"], "--image", item["image"], "--digest", item["digest"],
                    "--output", str(output), "--vm-disk", str(root / "disk.qcow2"), "--vm-input-images", str(records),
                    "--normal-guest", str(bundle)]
            disk = {key: value for key, value in item["guest_disk"].items() if key != "normal_guest"}
            with mock.patch.object(sys, "argv", argv), mock.patch.dict(os.environ, environment), \
                 mock.patch.object(release, "LOCK", self.lock), \
                 mock.patch.object(release.subprocess, "check_output", return_value=self.base.neon), \
                 mock.patch.object(release, "read_vm_disk", return_value=disk) as read_disk:
                release.main()
                self.assertEqual(json.loads(output.read_text()), item)
                self.assertEqual(read_disk.call_args.args[-1], normal.MODE)
                output.unlink()
                (bundle / "normal-readback.json").unlink()
                with self.assertRaises(ValueError): release.main()
                self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
