#!/usr/bin/env python3
"""从固定输入组装 normal Guest，生成离线 OCI 并独立读回最终根盘。"""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

import dsga_release
import normal_release
import ordinary_guard
import release


IMAGE_NAME = re.compile(r"[a-z0-9]+(?:[._-][a-z0-9]+)*(?::[0-9]+)?(?:/[a-z0-9]+(?:[._-][a-z0-9]+)*)*")
IMAGE_TAG = re.compile(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,127}")


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"Duplicate JSON key {key}")
        result[key] = value
    return result


def read_json(raw):
    return json.loads(raw, object_pairs_hook=unique_object)


def pinned_sha(value, pattern):
    return isinstance(value, str) and bool(pattern.fullmatch(value)) and value != "0" * len(value)


def pinned_digest(value):
    return isinstance(value, str) and value.startswith("sha256:") and pinned_sha(value[7:], release.SHA256)


def compact_profile(inputs):
    """取自独立内核构建记录。实际注册表由同一源码锁的 Builder 和读盘器核准。"""
    if "physical_kernel" not in inputs:
        return None
    kernel = inputs["physical_kernel"]
    checksums = {"kernel_artifact_sha256", "kernel_config_sha256", "kernel_notes_sha256"}
    if (not isinstance(kernel, dict) or set(kernel) != checksums | {"profile_id", "kernel_release"}
            or not all(pinned_sha(kernel[name], release.SHA256) for name in checksums)
            or kernel["kernel_artifact_sha256"] != inputs["kernel_sha256"]):
        raise ValueError("Compact kernel identity differs from the selected boot artifact")
    profile, version = kernel["profile_id"], kernel["kernel_release"]
    # 只限定协议族。具体版本和内核字节由 AutoScaling 同源校验，站点不维护第二份注册表。
    if (not isinstance(profile, str)
            or not re.fullmatch(r"neon-linux-[a-z0-9._-]+-dsga-compact-fixed-v[1-9][0-9]*", profile)
            or not isinstance(version, str) or not re.fullmatch(r"[a-zA-Z0-9._+-]+", version)):
        raise ValueError("Invalid Compact kernel profile or release")
    if ("ordinary_guard" in inputs or "runtime_elf_sha256" not in inputs
            or "base_sources" not in inputs
            or inputs["guest_autoscaling_source"] != release.LOCK["autoscaling_commit"]):
        raise ValueError("Compact requires the locked Builder source, base origins and all runtime ELF pins")
    return profile


def kernel_arguments(inputs, tag):
    """生成同一配置的装盘和独立读盘参数，普通路径不传任何覆盖项。"""
    if "physical_kernel" not in inputs:
        return {}, []
    if release.DSGA_VERSION.fullmatch(tag):
        raise ValueError("Compact cannot use the ordinary release tag")
    profile = inputs["physical_kernel"]["profile_id"]
    return {"PHYSICAL_KERNEL_PROFILE": profile}, ["--physical-kernel-profile", profile]


def check_kernel_readback(inputs, root):
    """原始根盘读回必须与事先锁定的五个字段完全一致，不从盘内反推构建输入。"""
    if "physical_kernel" not in inputs:
        if "physical_kernel" in root:
            raise ValueError("Unexpected physical kernel in ordinary readback")
        return {}
    if root.get("physical_kernel") != inputs["physical_kernel"]:
        raise ValueError("Compact kernel readback differs from the independent build")
    return {"physical_kernel_profile": root["physical_kernel"]["profile_id"], "physical_kernel": root["physical_kernel"]}


def read_inputs(path):
    value = read_json(path.read_bytes())
    images = ("base_image", "disk_tools_image", "kernel_image")
    files = ("builder_sha256", "kernel_sha256", "postgres_elf_sha256")
    sources = ("neon_source", "guest_autoscaling_source")
    required = {*images, *files, *sources, "postgres_major"}
    optional = {"runtime_elf_sha256", "ordinary_guard", "base_sources", "physical_kernel"}
    if (not isinstance(value, dict) or not required <= value.keys() <= required | optional
            or type(value["postgres_major"]) is not int or value["postgres_major"] not in (17, 18)):
        raise ValueError("Invalid normal Guest assembly inputs")
    for field in images:
        ref = value[field]
        name, separator, digest = ref.partition("@") if isinstance(ref, str) else ("", "", "")
        if not separator or not IMAGE_NAME.fullmatch(name) or not pinned_digest(digest):
            raise ValueError(f"Normal Guest {field} must use an immutable OCI digest")
    if (not all(pinned_sha(value[k], release.SHA256) for k in files)
            or not all(pinned_sha(value[k], release.SHA) for k in sources)):
        raise ValueError("Normal Guest files and source commits must be independently pinned")
    if "runtime_elf_sha256" in value:
        runtime = value["runtime_elf_sha256"]
        if (not isinstance(runtime, dict) or set(runtime) != {"compute_ctl", "neonvmd", "dsga_resource_guard"}
                or not all(pinned_sha(item, release.SHA256) for item in runtime.values())):
            raise ValueError("Normal Guest runtime executables must each be independently pinned")
    if "base_sources" in value:
        normal_release.base_sources(value["base_sources"], "v" + str(value["postgres_major"]), release.LOCK["registry"])
    compact_profile(value)
    if "ordinary_guard" in value:
        ordinary_guard.validate(value, pinned_sha, release.SHA, release.SHA256)
    return value


def file_sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inspect_manifest(reference):
    raw = subprocess.check_output(["docker", "buildx", "imagetools", "inspect", "--raw", reference])
    if reference.rsplit("@", 1)[1] != "sha256:" + hashlib.sha256(raw).hexdigest():
        raise ValueError("Normal Guest base manifest bytes differ from the requested digest")
    manifest = read_json(raw)
    if not isinstance(manifest, dict) or manifest.get("schemaVersion") != 2:
        raise ValueError("Invalid normal Guest base manifest")
    return manifest


def verify_base_provenance(inputs, postgres_source, package_lock_sha256):
    reference = inputs["base_image"]
    manifest = inspect_manifest(reference)
    if "manifests" in manifest:
        descriptors = manifest["manifests"]
        if not isinstance(descriptors, list):
            raise ValueError("Invalid normal Guest base manifest list")
        platforms = [
            descriptor.get("digest") for descriptor in descriptors
            if isinstance(descriptor, dict) and isinstance(descriptor.get("platform"), dict)
            and descriptor["platform"].get("os") == "linux" and descriptor["platform"].get("architecture") == "amd64"
        ]
        if len(platforms) != 1 or not pinned_digest(platforms[0]):
            raise ValueError("Normal Guest base lacks one immutable linux/amd64 manifest")
        reference = reference.rsplit("@", 1)[0] + "@" + platforms[0]
        manifest = inspect_manifest(reference)
    config = manifest.get("config")
    if not isinstance(config, dict) or not pinned_digest(config.get("digest")):
        raise ValueError("Normal Guest base lacks a pinned image configuration")
    image = read_json(subprocess.check_output([
        "docker", "buildx", "imagetools", "inspect", "--format", "{{json .Image}}", reference,
    ]))
    if not isinstance(image, dict) or (image.get("os"), image.get("architecture")) != ("linux", "amd64"):
        raise ValueError("Normal Guest base platform differs from linux/amd64")
    image_config = image.get("config")
    labels = image_config.get("Labels") if isinstance(image_config, dict) else None
    expected = {
        "org.opencontainers.image.revision": inputs["neon_source"],
        "io.neon.guest.autoscaling.source": inputs["guest_autoscaling_source"],
        "io.neon.pg.major": str(inputs["postgres_major"]),
        "io.neon.pg.source": postgres_source,
        "io.neon.ordinary.package-lock.sha256": package_lock_sha256,
    }
    # 历史内部候选仍按原格式读取。正式发行在调用前强制提供全套来源。
    if "base_sources" in inputs:
        sources = normal_release.base_sources(inputs["base_sources"], "v" + str(inputs["postgres_major"]),
                                              release.LOCK["registry"])
        expected.update(normal_release.base_labels(sources))
    if not isinstance(labels, dict) or any(labels.get(key) != value for key, value in expected.items()):
        raise ValueError("Normal Guest base source labels differ from the locked assembly inputs")
    # 标签从该平台基础镜像读回；既有独立验收继续验证内核、PG ELF 和根盘。
    return {"base_image": inputs["base_image"], "platform_image": reference,
            "config_digest": config["digest"], "labels": {key: labels[key] for key in expected}}


def docker_build(builder, dockerfile, context, destination, arguments, options=()):
    subprocess.run([
        "docker", "buildx", "build", "--builder", builder, "--platform", "linux/amd64", "--network=none",
        "--provenance=false", "--file", str(dsga_release.ROOT / "ci" / dockerfile), "--output", destination,
        *options, *[arg for name, value in arguments.items() for arg in ("--build-arg", f"{name}={value}")],
        str(context),
    ], check=True)


def assembly_receipt(directory, tag, inputs, pinned, postgres_source, packaging_source, disk_sha, execution=None):
    """Bind the packer's inputs to the independently verified final OCI."""
    metadata = read_json((directory / "oci-metadata.json").read_bytes())
    readback = read_json((directory / "normal-readback.json").read_bytes())
    ordinary = read_json((directory / "ordinary-input-readback.json").read_bytes())
    oci, root = readback["oci"], readback["root"]
    digest = metadata["containerimage.digest"]
    layers = oci.get("rootfs_diff_ids")
    if (not pinned_digest(digest) or readback.get("kind") != "normal-guest-oci-readback"
            or readback.get("protocol_version") != 1
            or oci.get("image_digest") != digest or oci.get("architecture") != pinned["architecture"]
            or not pinned_digest(oci.get("platform_manifest_digest"))
            or not pinned_digest(oci.get("config_digest"))
            or not isinstance(layers, list) or not layers or not all(pinned_digest(v) for v in layers)
            or readback.get("builder_sha256") != inputs["builder_sha256"]):
        raise ValueError("Independent normal Guest OCI readback differs from the produced image or Builder")
    expected_root = {
        "kind": "normal-guest-root-readback",
        "protocol_version": 1,
        "architecture": pinned["architecture"],
        "system_profile": "neon-dsga-normal-system-source-v3",
        "build_plan_sha256": pinned["build_plan_sha256"],
        "base_image_sha256": inputs["base_image"].rsplit(":", 1)[1],
        "postgres_major": inputs["postgres_major"],
        "postgres_elf_sha256": inputs["postgres_elf_sha256"],
    }
    if (any(root.get(key) != value for key, value in expected_root.items())
            or not all(pinned_sha(root.get(k), release.SHA256) for k in
                       ("system_manifest_sha256", "native_birth_manifest_sha256"))
            or ordinary.get("package_lock_sha256") != pinned["ordinary_package_lock_sha256"]
            or oci["assets"]["disk.qcow2"][-1]["material"]["sha256"] != disk_sha
            or oci["assets"]["vmlinuz"][-1]["material"]["sha256"] != inputs["kernel_sha256"]
            or not pinned_sha(packaging_source, release.SHA)):
        raise ValueError("Independent normal Guest root readback differs from the locked material")
    runtime = inputs.get("runtime_elf_sha256")
    if runtime is not None and root.get("runtime_elf_sha256") != runtime:
        raise ValueError("Independent normal Guest runtime ELF readback differs from the locked material")
    paths = ("assembly-inputs.json", "base-provenance.json", "ordinary-input-readback.json",
             "normal-readback.json", "oci-metadata.json", "guest.oci.tar")
    return {
        "kind": "normal-guest-assembly", "protocol_version": 1, "build_mode": "normal-split-v3",
        "image": tag + "@" + digest, "architecture": pinned["architecture"],
        "packaging_source": packaging_source, "compute_source": inputs["neon_source"],
        "guest_autoscaling_source": inputs["guest_autoscaling_source"],
        "postgres_source": postgres_source, "postgres_major": inputs["postgres_major"],
        "disk_sha256": disk_sha, "kernel_sha256": inputs["kernel_sha256"],
        "system_manifest_sha256": root["system_manifest_sha256"],
        "native_birth_manifest_sha256": root["native_birth_manifest_sha256"],
        **check_kernel_readback(inputs, root),
        **({"runtime_elf_sha256": runtime} if runtime is not None else {}),
        **({"execution": execution} if execution is not None else {}),
        "files_sha256": {name: file_sha(directory / name) for name in paths},
    }


def retain_root_bindings(disk, candidate, receipt):
    """以独立读盘的原始字节摘要验证清单，不能从预期输入反推。"""
    for name, key in (("native-build.json", "native_birth_manifest_sha256"),
                      ("dsga-normal-system-source.json", "system_manifest_sha256")):
        original = disk / name
        if original.is_symlink() or not original.is_file():
            raise ValueError(f"Missing original Guest binding material: {name}")
        staged = candidate / name
        with original.open("rb") as source, staged.open("xb") as target:
            shutil.copyfileobj(source, target)
        if not staged.stat().st_size or file_sha(staged) != receipt.get(key):
            raise ValueError(f"Guest binding material differs from independent root readback: {name}")
        if name == "dsga-normal-system-source.json" and "physical_kernel" in receipt:
            if read_json(staged.read_bytes()).get("kernel") != receipt["physical_kernel"]:
                raise ValueError("Compact System3 kernel differs from the retained root receipt")


@contextmanager
def assembly_workspace(output):
    """失败时保留本次私有工作区。仅成功时移交候选，再释放临时根盘。"""
    if output.is_symlink() or output.exists():
        raise FileExistsError(output)
    scratch = Path(tempfile.mkdtemp(prefix=".normal-guest-", dir=output.parent))
    try:
        candidate = scratch / "candidate"
        candidate.mkdir(mode=0o700)
        yield scratch, candidate
        if output.is_symlink() or output.exists():
            raise FileExistsError(output)
        candidate.rename(output)
    except BaseException as error:
        # 原异常和退出码不变。独立重试用新目录，禁止覆盖前次尝试。
        error.add_note(f"Normal Guest work retained next to output in {scratch.name}")
        raise
    # 原盘与 OCI 已核对，正式目录只含既定文件。先释放临时盘再从 registry 独立取盘。
    shutil.rmtree(scratch)


def pack(args):
    inputs = read_inputs(args.inputs)
    repository, separator, tag = args.tag.rpartition(":")
    if not separator or not IMAGE_NAME.fullmatch(repository) or not IMAGE_TAG.fullmatch(tag):
        raise ValueError("Guest archive must use an explicit OCI repository and tag")
    kernel_args, kernel_readback_args = kernel_arguments(inputs, tag)
    major = inputs["postgres_major"]
    root = dsga_release.ROOT
    lock = release.LOCK
    pinned = dsga_release.verify_normal_guest_input_lock(lock)
    plan = root / "compute/normal-build-plan-amd64.json"
    ordinary = root / "compute/normal-ordinary-package-lock-amd64.json"
    builder = args.vm_builder.resolve(strict=True)
    if file_sha(builder) != inputs["builder_sha256"]:
        raise ValueError("Normal Guest Builder bytes differ from the pinned input")
    packaging_source = subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"], text=True).strip()
    # 收据引用准确的包装源码。相关已跟踪输入有修改时，禁止给产物记入提交身份。
    subprocess.run(["git", "-C", str(root), "diff", "--quiet", packaging_source, "--",
                    "ci", str(plan.relative_to(root)), str(ordinary.relative_to(root))], check=True)
    autoscaling = args.autoscaling_source.resolve(strict=True)
    readback = autoscaling / "ci/distribution.py"
    actual = subprocess.check_output(["git", "-C", str(autoscaling), "rev-parse", "HEAD"], text=True).strip()
    # Only the exact ordinary parent uses its original independent reader.
    replacement = inputs.get("ordinary_guard")
    if replacement is not None and release.DSGA_VERSION.fullmatch(tag):
        raise ValueError("Ordinary Guard replacements require an internal candidate tag")
    expected_reader = inputs["guest_autoscaling_source"] if replacement is not None else lock["autoscaling_commit"]
    if actual != expected_reader:
        raise ValueError("Independent Guest readback must use the locked Autoscaling source")
    subprocess.run(["git", "-C", str(autoscaling), "diff", "--quiet", actual, "--",
                    "ci/distribution.py", "ci/distribution.json"], check=True)
    execution = None
    if release.DSGA_VERSION.fullmatch(tag):
        execution = release.validate_current_execution(tag)
        # 发行物统一用本次工作流的准确源码和独立的实际 ELF 输入。
        if (repository != f"{lock['registry']}/vm-compute-node-v{major}"
                or inputs["neon_source"] != packaging_source
                or inputs["guest_autoscaling_source"] != actual
                or "base_sources" not in inputs or "runtime_elf_sha256" not in inputs):
            raise ValueError("Normal Guest release assembly must use the current run's locked product material")
    # 只解析父路径，末级悬空链接也属于冲突，不能把原件移到链接目标。
    output = args.output.parent.resolve() / args.output.name
    postgres_source = lock["postgres"][f"v{major}"]
    with assembly_workspace(output) as (scratch, candidate):
        (candidate / "assembly-inputs.json").write_text(json.dumps(inputs, indent=2, sort_keys=True) + "\n")
        base_provenance = verify_base_provenance(inputs, postgres_source, pinned["ordinary_package_lock_sha256"])
        (candidate / "base-provenance.json").write_text(json.dumps(base_provenance, indent=2, sort_keys=True) + "\n")
        context = scratch / "input"
        context.mkdir()
        guard_args = ordinary_guard.stage(context, inputs, args.ordinary_guard,
                                          args.ordinary_guard_build_receipt, read_json, file_sha)
        shutil.copyfile(plan, context / "build-plan.json")
        shutil.copyfile(ordinary, context / "package-lock.json")
        staged_builder = context / "vm-builder"
        shutil.copyfile(builder, staged_builder)
        staged_builder.chmod(0o500)
        if file_sha(staged_builder) != inputs["builder_sha256"]:
            raise ValueError("Staged Normal Guest Builder differs from the pinned input")
        original = args.ordinary_source_root.resolve(strict=True)
        # Builder 非零退出也保留已经产生的原始 stdout，仅供本次私有诊断。
        builder_readback = scratch / "builder-input-readback.json"
        with builder_readback.open("xb") as target:
            subprocess.run([
                staged_builder, "--system-mode=normal-split-v3", "--normal-ordinary-controls-version=2",
                f"--normal-ordinary-package-lock={ordinary}",
                f"--normal-ordinary-package-lock-sha256={pinned['ordinary_package_lock_sha256']}",
                f"--normal-ordinary-input-root={original}",
            ], check=True, stdout=target)
        # 文件集合来自已锁定的包清单。容器在使用暂存输入前重新校验全部文件。
        for path in read_json(ordinary.read_bytes())["inputs"]:
            stage = context / "ordinary-sources" / path
            stage.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(original / path, stage)
        disk = scratch / "disk"
        docker_build(args.buildx_builder, "normal-guest-disk.Dockerfile", context, f"type=local,dest={disk}", {
            "GUEST_BASE_IMAGE": inputs["base_image"], "DISK_TOOLS_IMAGE": inputs["disk_tools_image"],
            "BUILD_PLAN_SHA256": pinned["build_plan_sha256"], "PACKAGE_LOCK_SHA256": pinned["ordinary_package_lock_sha256"],
            "VM_BUILDER_SHA256": inputs["builder_sha256"], "POSTGRES_MAJOR": str(major),
            "POSTGRES_SHA256": inputs["postgres_elf_sha256"], **guard_args,
            **kernel_args,
        }, ("--target", "disk"))
        generated = disk / "ordinary-input-readback.json"
        if read_json(generated.read_bytes()) != read_json(builder_readback.read_bytes()):
            raise ValueError("Guest build observed a different ordinary source tree")
        shutil.copyfile(generated, candidate / generated.name)
        disk_sha = file_sha(disk / "disk.qcow2")
        archive, metadata = candidate / "guest.oci.tar", candidate / "oci-metadata.json"
        docker_build(args.buildx_builder, "normal-guest-oci.Dockerfile", disk, f"type=oci,dest={archive}", {
            "BOOT_KERNEL_IMAGE": inputs["kernel_image"], "NEON_SOURCE": inputs["neon_source"],
            "AUTOSCALING_SOURCE": inputs["guest_autoscaling_source"], "POSTGRES_SOURCE": postgres_source,
            "POSTGRES_MAJOR": str(major), "ORDINARY_PACKAGE_LOCK_SHA256": pinned["ordinary_package_lock_sha256"],
        }, ("--metadata-file", str(metadata), "--tag", args.tag))
        digest = read_json(metadata.read_bytes())["containerimage.digest"]
        runtime = inputs.get("runtime_elf_sha256")
        runtime_args = []
        if runtime is not None:
            # 独立验证器从最终 ext4 重算摘要。缺文件、旧 Builder 或原盘 ELF
            # 任一不符都会在发布完成目录之前失败。
            runtime_path = scratch / "runtime-elf-sha256.json"
            runtime_path.write_text(json.dumps(runtime, sort_keys=True) + "\n")
            runtime_args = ["--runtime-elf-sha256", str(runtime_path)]
        subprocess.run([
            "python3", str(readback), "verify-normal-guest-oci", "--archive", str(archive), "--image-digest", digest,
            "--disk-sha256", disk_sha, "--kernel-sha256", inputs["kernel_sha256"], "--builder", str(staged_builder),
            "--builder-sha256", inputs["builder_sha256"], "--plan", str(plan), "--plan-sha256", pinned["build_plan_sha256"],
            "--base-sha256", inputs["base_image"].rsplit(":", 1)[1], "--postgres-major", str(major),
            "--postgres-sha256", inputs["postgres_elf_sha256"], *runtime_args,
            *kernel_readback_args,
            "--output", str(candidate / "normal-readback.json"),
        ], check=True, cwd=scratch, env={**os.environ, "TMPDIR": str(scratch)})
        receipt = assembly_receipt(candidate, args.tag, inputs, pinned, postgres_source, packaging_source, disk_sha, execution)
        # 私有组装也要在临时根盘清理前留存两份原件，供 read_bundle 和后续独立核验。
        # 摘要来自最终镜像的独立读盘。保留原件不签发发行身份。
        retain_root_bindings(disk, candidate, receipt)
        if replacement is not None:
            system = read_json((candidate / "dsga-normal-system-source.json").read_bytes())
            ordinary_guard.verify_system(system, inputs, (context / "ordinary-guard").stat().st_size)
            receipt["ordinary_guard"] = replacement
            receipt["lfc_sha256"] = guard_args["LFC_SHA256"]
        (candidate / "assembly-receipt.json").write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("inputs", "vm-builder", "ordinary-source-root", "autoscaling-source", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--buildx-builder", required=True)
    parser.add_argument("--ordinary-guard", type=Path)
    parser.add_argument("--ordinary-guard-build-receipt", type=Path)
    parser.add_argument("--tag", required=True)
    pack(parser.parse_args())


if __name__ == "__main__":
    main()
