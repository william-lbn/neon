"""消费 normal Guest 原打包/读回证据；不授予实例或物理缩容资格。"""
import hashlib
import json
from pathlib import Path
import re

MODE = "normal-split-v3"
VERSIONS = {"v17", "v18"}
EXTRA_IMAGES = {"normal-guest-base-v17", "normal-guest-base-v18", "vm-kernel-normal"}
DOCUMENTS = {"assembly-inputs.json", "base-provenance.json", "ordinary-input-readback.json",
             "normal-readback.json", "oci-metadata.json"}
HASH = re.compile(r"[a-f0-9]{64}")


def ordinary_vector_config(template: bytes) -> bytes:
    """Render only the ordinary controls v2 data directory, as vm-builder does.

    Collector policy stays in the locked autoscaling source. Inventory creation
    independently compares the whole file against the embedded builder asset.
    """
    marker = b"data_dir: /tmp\n"
    if (marker not in template.splitlines(keepends=True) or template.count(marker) != 1
            or sum(line.lstrip().startswith(b"data_dir:") for line in template.splitlines()) != 1
            or not template.endswith(b"\n") or b"\x00" in template or len(template) + 32 > 64 * 1024):
        raise ValueError("Normal Guest vector template differs from the controls v2 contract")
    return template.replace(marker, b"data_dir: /run/neon-ordinary/logs\n", 1)


def require(condition, message):
    if not condition:
        raise ValueError("Normal Guest " + message)


def checksum(value):
    return isinstance(value, str) and HASH.fullmatch(value) is not None and value != "0" * 64


def digest(value):
    return isinstance(value, str) and value.startswith("sha256:") and checksum(value[7:])


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, "JSON has duplicate fields")
        result[key] = value
    return result


def document(raw):
    require(isinstance(raw, str) and len(raw.encode()) <= 8 << 20, "document is absent or oversized")
    value = json.loads(raw, object_pairs_hook=unique_object,
                       parse_constant=lambda _: require(False, "JSON contains a non-finite number"))
    require(isinstance(value, dict), "document must be an object")
    return value


def same(value, expected, message):
    require(isinstance(value, dict) and all(type(value.get(k)) is type(v) and value[k] == v
            for k, v in expected.items()), message)


def image_reference(item):
    return item["image"] + "@" + item["digest"]


def immutable_reference(item):
    # Packer输入不接受tag，发行record本身仍用同run不可变tag。
    return item["image"].rsplit(":", 1)[0] + "@" + item["digest"]


# 只接受完整的三项不可变输入。基底的 repository 和 tag 不能代替实际来源。
def base_sources(value, version, registry):
    require(version in VERSIONS and isinstance(value, dict)
            and set(value) == {"carrier", "compute", "daemon"}, "base sources are incomplete")
    for role, ref in value.items():
        name, sep, pin = ref.partition("@") if isinstance(ref, str) else ("", "", "")
        require(sep and digest(pin), "base source digest is missing or invalid")
        if role == "carrier":
            require(re.fullmatch(re.escape(registry) + r"/[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*", name)
                    is not None, "carrier image is outside the assembly registry")
        else:
            expected = "compute-node-" + version if role == "compute" else "neonvm-daemon"
            require(name == registry + "/" + expected, "base source role or PostgreSQL major differs")
    # 同一份内容即使换仓库名，也不能同时表示多个来源。
    require(len({ref.partition("@")[2] for ref in value.values()}) == 3, "base source digests overlap")
    return dict(value)


def base_labels(sources):
    return {"io.neon.guest." + role: ref for role, ref in sources.items()}


def declared(images):
    selected = set()
    for version in VERSIONS:
        item = images.get("vm-compute-node-" + version, {})
        require(isinstance(item, dict), "VM disk record is malformed")
        disk = item.get("guest_disk", {})
        require(isinstance(disk, dict), "VM disk proof is malformed")
        if disk.get("system_mode") == MODE:
            selected.add(version)
    require(not selected or selected == VERSIONS, "VM disk PG17 and PG18 must declare normal together")
    return bool(selected)


_PACKAGE_LOCK = Path(__file__).resolve().parents[1] / "compute/normal-ordinary-package-lock-amd64.json"


def _ordinary_package(expected):
    # 发行锁约束的是整个文件的原始字节。输入路径和派生文件不能由读回者自行指定。
    require(not _PACKAGE_LOCK.parent.is_symlink(), "ordinary package lock directory is invalid")
    raw = _artifact_bytes(_PACKAGE_LOCK, 256 << 10)
    require(hashlib.sha256(raw).hexdigest() == expected, "ordinary package lock differs from the pinned bytes")
    package = document(raw.decode("utf-8"))
    same(package, {"scope": "normal-stock-udev-rootdisk-inputs-v1", "protocol_version": 1},
         "ordinary package lock protocol differs")
    inputs, files = package.get("inputs"), package.get("files")
    require(set(package) == {"scope", "protocol_version", "inputs", "files"}
            and isinstance(inputs, dict) and len(inputs) == 31
            and all(name.startswith(("apk/", "privsep-build/")) and checksum(pin) for name, pin in inputs.items())
            and isinstance(files, list) and len(files) == 74, "ordinary package lock inventory differs")
    previous = ""
    for item in files:
        require(isinstance(item, dict) and set(item) == {"path", "input", "member", "sha256", "bytes"}
                and isinstance(item["path"], str) and item["path"].startswith("/") and item["path"] > previous
                and isinstance(item["input"], str) and item["input"] in inputs
                and isinstance(item["member"], str) and item["member"] and checksum(item["sha256"])
                and isinstance(item["bytes"], str) and re.fullmatch("[1-9][0-9]{0,7}", item["bytes"])
                and int(item["bytes"]) <= 64 << 20, "ordinary package file lock is invalid")
        previous = item["path"]
    return package


def _ordinary_inputs(observed, pin):
    package = _ordinary_package(pin)
    same(observed, {"kind": "normal-ordinary-input-readback", "protocol_version": 1,
                    "package_lock_sha256": pin, "derived_file_count": len(package["files"])},
         "ordinary package proof differs")
    entries = observed.get("inputs")
    require(set(observed) == {"kind", "protocol_version", "package_lock_sha256", "derived_file_count", "inputs"}
            and isinstance(entries, list) and len(entries) == len(package["inputs"]),
            "ordinary input inventory differs")
    # Builder 按路径排序输出。锁固定摘要，长度来自真实输入的有界读取。
    for entry, (name, pin) in zip(entries, sorted(package["inputs"].items()), strict=True):
        same(entry, {"path": name, "sha256": pin}, "ordinary input path or digest differs")
        require(set(entry) == {"path", "sha256", "bytes"}
                and type(entry["bytes"]) is int and 0 < entry["bytes"] <= 256 << 20,
                "ordinary input byte count is invalid")
    return package


def _native_birth(raw, receipt, docs):
    # Bind the original NativeBirth bytes to both the mounted root and its receipt.
    # Semantic validation belongs to the independent disk reader. Keep the raw file private.
    root = docs["normal-readback.json"].get("root")
    digest = hashlib.sha256(raw).hexdigest()
    require(isinstance(root, dict) and digest == root.get("native_birth_manifest_sha256")
            == receipt.get("native_birth_manifest_sha256"), "native birth manifest digest differs")
    document(raw.decode("utf-8"))


def _ordinary_system(raw, receipt, docs):
    # 仅在 record 阶段读取私有 System3 原件。独立读盘摘要和装配摘要须同时吻合，
    # 发行记录仍只携带原格式的读回凭证，不导出系统清单。
    digest = hashlib.sha256(raw).hexdigest()
    root = docs["normal-readback.json"].get("root")
    require(isinstance(root, dict) and checksum(root.get("base_image_sha256"))
            and digest == root.get("system_manifest_sha256") == receipt.get("system_manifest_sha256"),
            "ordinary system manifest digest differs")
    system = document(raw.decode("utf-8"))
    same(system, {"protocol_version": 3, "profile_id": "neon-dsga-normal-system-source-v3",
                  "declared_image_sha256": root["base_image_sha256"]}, "ordinary system source differs")
    observed = docs["ordinary-input-readback.json"]
    package = _ordinary_inputs(observed, observed.get("package_lock_sha256"))
    files = system.get("files")
    require(isinstance(files, list), "ordinary system file list is absent")
    actual = {}
    for entry in files:
        require(isinstance(entry, dict) and isinstance(entry.get("path"), str) and entry["path"]
                and entry["path"] not in actual, "ordinary system file path is invalid or duplicated")
        actual[entry["path"]] = entry
    # 系统还包含运行时与其他组件；这里只核该锁要求的每一个路径，不截断其他项。
    for item in package["files"]:
        same(actual.get(item["path"]), {"bytes": int(item["bytes"]), "sha256": item["sha256"]},
             "ordinary derived file differs from the package lock")


def read_bundle(directory):
    """原完成目录只读取一次；JSON原字节保留到manifest以复核producer摘要。"""
    directory = Path(directory)
    def read(name):
        path = directory / name
        require(path.is_file() and not path.is_symlink(), "bundle requires original regular files")
        return path
    assembly = read("assembly-receipt.json").read_bytes().decode("utf-8")
    docs = {name: read(name).read_bytes().decode("utf-8") for name in sorted(DOCUMENTS)}
    archive = read("guest.oci.tar")
    require(archive.stat().st_size > 0, "OCI archive is empty")
    with archive.open("rb") as stream:
        archive_sha = hashlib.file_digest(stream, "sha256").hexdigest()
    proof = {"assembly_json": assembly, "documents": docs, "archive_sha256": archive_sha}
    receipt, parsed = unpack(proof)
    _native_birth(_artifact_bytes(read("native-build.json"), 8 << 20), receipt, parsed)
    _ordinary_system(_artifact_bytes(read("dsga-normal-system-source.json"), 8 << 20), receipt, parsed)
    return proof


def unpack(proof):
    require(isinstance(proof, dict) and set(proof) == {"assembly_json", "documents", "archive_sha256"},
            "assembly evidence is missing")
    receipt = document(proof["assembly_json"])
    docs = proof["documents"]
    require(isinstance(docs, dict) and set(docs) == DOCUMENTS, "original readback documents are incomplete")
    hashes = receipt.get("files_sha256")
    require(isinstance(hashes, dict) and set(hashes) == DOCUMENTS | {"guest.oci.tar"}
            and all(checksum(value) for value in hashes.values()), "file digest set is incomplete")
    parsed = {}
    for name, raw in docs.items():
        parsed[name] = document(raw)
        require(hashlib.sha256(raw.encode()).hexdigest() == hashes[name], "original document digest differs: " + name)
    require(checksum(proof["archive_sha256"]) and proof["archive_sha256"] == hashes["guest.oci.tar"],
            "OCI archive digest differs")
    return receipt, parsed


def verify(proof, item, images, lock, neon_commit, execution):
    receipt, docs = unpack(proof)
    # Compact 复用根盘格式，不能凭相同的格式和有效摘要进入普通版发行。
    for record in (receipt, docs["assembly-inputs.json"], docs["normal-readback.json"].get("root")):
        if isinstance(record, dict):
            require({"physical_kernel", "physical_kernel_profile"}.isdisjoint(record),
                    "explicit physical kernel cannot be released as an ordinary Guest")
    version = item["name"].removeprefix("vm-compute-node-")
    require(version in VERSIONS, "is only supported for PG17 and PG18")
    major = int(version[1:])
    # record入口可以先于全发行汇总，故其每个实际输入仍独立核原run及源码。
    tag = item["image"].rsplit(":", 1)[1]
    names = {"compute-node-" + version, "normal-guest-base-" + version,
             "vm-kernel-normal", "neonvm-runner", "neonvm-daemon", "vm-builder"}
    for name in names:
        auto = name in {"vm-kernel-normal", "neonvm-runner", "neonvm-daemon", "vm-builder"}
        original = images.get(name)
        same(original, {"kind": "runtime", "name": name, "architecture": "linux/amd64", "execution": execution,
                        "image": f"{lock['registry']}/{name}:{tag}",
                        "source_repository": lock["autoscaling_repository"] if auto else "william-lbn/neon",
                        "source_commit": lock["autoscaling_commit"] if auto else neon_commit},
             "input image source or run/attempt differs: " + name)
        require(digest(original.get("digest")), "input image digest is invalid")
    pinned = lock.get("normal_guest_inputs")
    require(isinstance(pinned, dict) and pinned.get("architecture") == "linux/amd64"
            and all(checksum(pinned.get(k)) for k in ("build_plan_sha256", "ordinary_package_lock_sha256")),
            "build plan and ordinary package lock are required")
    same(receipt, {"kind": "normal-guest-assembly", "protocol_version": 1, "build_mode": MODE,
                  "image": image_reference(item), "architecture": "linux/amd64", "execution": execution,
                  "packaging_source": neon_commit, "compute_source": neon_commit,
                  "guest_autoscaling_source": lock["autoscaling_commit"],
                  "postgres_source": lock["postgres"][version], "postgres_major": major},
         "assembly source, image or run/attempt differs")
    require(all(checksum(receipt.get(k)) for k in ("disk_sha256", "kernel_sha256", "system_manifest_sha256", "native_birth_manifest_sha256")),
            "disk, kernel, System or NativeBirth digest is absent")
    require(item["guest_disk"]["sha256"] == receipt["disk_sha256"], "published VM disk differs from assembly")
    inputs = docs["assembly-inputs.json"]
    refs = {"base_image": immutable_reference(images["normal-guest-base-" + version]),
            "kernel_image": immutable_reference(images["vm-kernel-normal"]),
            "disk_tools_image": immutable_reference(images["neonvm-runner"])}
    compute, daemon, builder = (images[name] for name in ("compute-node-" + version, "neonvm-daemon", "vm-builder"))
    # 原native gate独立构建，ELF可以不同。这里只绑定同run正式compute镜像的提取值。
    require(compute.get("postgres_source") == lock["postgres"][version] and checksum(compute.get("postgres_elf_sha256")),
            "compute image lacks its independently extracted PostgreSQL artifact")
    compute_elf, daemon_elf = compute.get("runtime_elf_sha256"), daemon.get("runtime_elf_sha256")
    require(isinstance(compute_elf, dict) and set(compute_elf) == {"compute_ctl"}
            and isinstance(daemon_elf, dict) and set(daemon_elf) == {"neonvmd", "dsga_resource_guard"},
            "source images lack independent Compute/Daemon/Guard ELF digests")
    runtime = {**compute_elf, **daemon_elf}
    require(all(checksum(value) for value in runtime.values()) and checksum(builder.get("builder_sha256")),
            "runtime or Builder digest is invalid")
    # 原始基底回执、组装输入、平台 config 标签和本次两个运行镜像均须一致。
    sources = base_sources(images["normal-guest-base-" + version].get("base_sources"), version, lock["registry"])
    same(sources, {"compute": immutable_reference(compute), "daemon": immutable_reference(daemon)},
         "base sources differ from same-run Compute/Daemon")
    require("ordinary_guard" not in receipt and "ordinary_guard" not in inputs,
            "an ordinary Guard candidate cannot be promoted as a full assembly")
    same(inputs, {**refs, "base_sources": sources, "neon_source": neon_commit, "guest_autoscaling_source": lock["autoscaling_commit"],
                  "postgres_major": major, "postgres_elf_sha256": compute["postgres_elf_sha256"],
                  "builder_sha256": builder["builder_sha256"], "kernel_sha256": receipt["kernel_sha256"],
                  "runtime_elf_sha256": runtime}, "assembly inputs differ from same-run immutable artifacts")
    require(receipt.get("runtime_elf_sha256") == runtime, "assembly runtime ELF digests differ")
    base = docs["base-provenance.json"]
    same(base, {"base_image": refs["base_image"]}, "base provenance differs from the original base image")
    platform = base.get("platform_image", "")
    require(isinstance(platform, str) and platform.partition("@")[0] == refs["base_image"].partition("@")[0]
            and digest(platform.partition("@")[2]) and digest(base.get("config_digest")), "base platform/config is unpinned")
    same(base.get("labels"), {**base_labels(sources), "org.opencontainers.image.revision": neon_commit,
                             "io.neon.guest.autoscaling.source": lock["autoscaling_commit"],
                             "io.neon.pg.major": str(major), "io.neon.pg.source": lock["postgres"][version],
                             "io.neon.ordinary.package-lock.sha256": pinned["ordinary_package_lock_sha256"]},
         "base source labels differ")
    _ordinary_inputs(docs["ordinary-input-readback.json"], pinned["ordinary_package_lock_sha256"])
    readback = docs["normal-readback.json"]
    same(readback, {"kind": "normal-guest-oci-readback", "protocol_version": 1,
                    "builder_sha256": builder["builder_sha256"]}, "final OCI readback is absent")
    oci = readback.get("oci")
    same(oci, {"image_digest": item["digest"], "architecture": "linux/amd64"}, "final OCI identity differs")
    require(digest(oci.get("platform_manifest_digest")) and digest(oci.get("config_digest"))
            and isinstance(oci.get("rootfs_diff_ids"), list) and oci["rootfs_diff_ids"]
            and all(digest(value) for value in oci["rootfs_diff_ids"]), "final OCI config/layers are incomplete")
    same(docs["oci-metadata.json"], {"containerimage.digest": item["digest"]}, "producer OCI digest differs")
    for name, expected in (("disk.qcow2", receipt["disk_sha256"]), ("vmlinuz", receipt["kernel_sha256"])):
        history = oci.get("assets", {}).get(name)
        require(isinstance(history, list) and history, "final disk/kernel layer history is absent")
        for layer in history:
            require(isinstance(layer, dict) and digest(layer.get("layer_digest")), "asset layer identity is invalid")
            material = layer.get("material")
            require(material is None or isinstance(material, dict) and checksum(material.get("sha256"))
                    and type(material.get("size")) is int and material["size"] > 0, "asset material is invalid")
        require(history[-1].get("material") is not None and history[-1]["material"]["sha256"] == expected,
                "final visible disk/kernel differs from the assembly")
    same(readback.get("root"), {"kind": "normal-guest-root-readback", "protocol_version": 1,
          "architecture": "linux/amd64", "system_profile": "neon-dsga-normal-system-source-v3",
          "build_plan_sha256": pinned["build_plan_sha256"], "base_image_sha256": refs["base_image"].rsplit(":", 1)[1],
          "postgres_major": major, "postgres_elf_sha256": compute["postgres_elf_sha256"],
          "system_manifest_sha256": receipt["system_manifest_sha256"],
          "native_birth_manifest_sha256": receipt["native_birth_manifest_sha256"], "runtime_elf_sha256": runtime},
         "final root differs from the independently built artifacts")
    return receipt


def verify_kernel(capabilities, images):
    kernel = capabilities.get("normal_kernel")
    same(kernel, {"image": image_reference(images["vm-kernel-normal"]), "normal_metadata_guard": True,
                  "normal_qualification": False}, "normal kernel OCI/capability proof is absent")
    require(all(checksum(kernel.get(k)) for k in ("artifact_sha256", "config_sha256", "notes_sha256"))
            and all(isinstance(kernel.get(k), str) and kernel[k].strip() for k in ("release", "profile")),
            "actual normal kernel build identity is incomplete")
    # 两版均经过独立校验后再比较输入长度。单版 record 阶段没有另一版的回执。
    observations = []
    for version in sorted(VERSIONS):
        receipt, docs = unpack(images["vm-compute-node-" + version]["guest_disk"]["normal_guest"])
        observations.append(docs["ordinary-input-readback.json"]["inputs"])
        require(receipt["kernel_sha256"] == kernel["artifact_sha256"], "Guest boot kernel differs from the actual normal kernel")
    require(observations[0] == observations[1], "ordinary observations differ between PostgreSQL majors")
    return kernel


# 只有工作流的布尔输入能决定本次构建意图。以下检查使用已通过 make_manifest
# 的对象；不修改发行格式，也不将 CI 索引视为私有原件或运行资格。
def verify_guest_intent(manifest, requested, artifacts):
    images = manifest["images"]
    require(type(requested) is bool and declared(images) is requested,
            "requested mode differs from the two published Guests")
    if not requested:
        return

    execution = manifest["execution"]
    attempt = execution["run_attempt"]
    root = Path(artifacts)
    hashes = root / "normal-guest-hashes"
    records = root / "images"
    for directory in (root, hashes, records):
        require(directory.is_dir() and not directory.is_symlink(), "missing or unsafe CI artifact directory")
    names = {v: f"normal-guest-hashes-{v}-attempt{attempt}" for v in VERSIONS}
    _exact_artifact(hashes, set(names.values()))
    for version, name in sorted(names.items()):
        index_dir = hashes / name
        _exact_artifact(index_dir, {"index.json"})
        raw = _artifact_bytes(index_dir / "index.json", 8192)
        index = document(raw.decode("ascii"))
        same(index, {"schema": "normal-guest-hashes-v1", "pg": version,
                     "source": manifest["neon_commit"], "run": execution["run_id"], "attempt": attempt},
             "CI index belongs to another source, major or attempt")
        require(set(index) == {"schema", "pg", "source", "run", "attempt", "files", "sums", "records"}
                and checksum(index["sums"])
                and raw == (json.dumps(index, sort_keys=True, separators=(",", ":")) + "\n").encode("ascii"),
                "noncanonical or incomplete CI index")

        # 同次上传的两份 JSON 用原始字节核摘要。逻辑内容另与已验证的 manifest
        # 比较，不能靠重新序列化 manifest 猜测原始文件的键顺序、缩进和行尾。
        base = "normal-guest-base-" + version
        vm = "vm-compute-node-" + version
        directory = records / f"images-vm-compute-{version}-attempt{attempt}"
        require(directory.is_dir() and not directory.is_symlink(), "missing original VM artifact")
        nested = directory / ("normal-" + version)
        if nested.exists() or nested.is_symlink():
            _exact_artifact(directory, {nested.name})
            directory = nested
        _exact_artifact(directory, {base + ".json", vm + ".json"})
        digests = {}
        for key in (base, vm):
            payload = _artifact_bytes(directory / (key + ".json"), 128 << 20)
            record = json.loads(payload.decode("utf-8"), object_pairs_hook=unique_object)
            require(json.dumps(record, sort_keys=True, allow_nan=False)
                    == json.dumps(images[key], sort_keys=True, allow_nan=False),
                    "CI runtime record differs from the verified manifest")
            digests[key + ".json"] = hashlib.sha256(payload).hexdigest()
        require(index["records"] == digests, "original CI runtime record bytes differ")

        # 独立关联两次 registry 原始 manifest、打包输入、读盘和原始清单。
        # 基底 OCI 整包、基底元数据以及 SHA256SUMS 仍须在私有归档逐字节核清。
        guest = images[vm]["guest_disk"]["normal_guest"]
        receipt, _ = unpack(guest)
        sources = (json.dumps(images[base]["base_sources"], sort_keys=True) + "\n").encode()
        known = {
            **receipt["files_sha256"],
            "assembly-receipt.json": hashlib.sha256(guest["assembly_json"].encode()).hexdigest(),
            "base-sources.json": hashlib.sha256(sources).hexdigest(),
            "base-registry-after.json": images[base]["digest"].removeprefix("sha256:"),
            "guest-registry-after.json": images[vm]["digest"].removeprefix("sha256:"),
            "native-build.json": receipt["native_birth_manifest_sha256"],
            "dsga-normal-system-source.json": receipt["system_manifest_sha256"],
        }
        files = index["files"]
        require(isinstance(files, dict) and set(files) == set(known) | {"base.oci.tar", "base-metadata.json"}
                and all(checksum(value) for value in files.values()), "invalid CI file inventory")
        same(files, known, "CI index differs from the validated assembly or registry readback")


def _exact_artifact(directory, expected):
    require(not directory.is_symlink() and directory.is_dir()
            and {item.name for item in directory.iterdir()} == expected,
            "CI artifact is missing, extra or misplaced")


def _artifact_bytes(path, limit):
    require(not path.is_symlink() and path.is_file() and 0 < path.stat().st_size <= limit,
            "CI evidence requires a bounded regular file")
    return path.read_bytes()
