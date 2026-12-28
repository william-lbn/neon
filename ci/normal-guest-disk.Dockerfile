# 将已锁定的普通系统根与原始包输入组装成 normal Guest 磁盘。
# 构建阶段只使用两个映像摘要和当前构建上下文，全程不安装或下载包。
ARG GUEST_BASE_IMAGE
ARG DISK_TOOLS_IMAGE
FROM ${GUEST_BASE_IMAGE} AS guest-base
FROM ${DISK_TOOLS_IMAGE} AS disk-build

ARG GUEST_BASE_IMAGE
ARG DISK_TOOLS_IMAGE
ARG BUILD_PLAN_SHA256
ARG PACKAGE_LOCK_SHA256
ARG VM_BUILDER_SHA256
ARG POSTGRES_MAJOR
ARG POSTGRES_SHA256
ARG ORDINARY_GUARD_SHA256=""
ARG BASE_GUARD_SHA256=""
ARG LFC_SHA256=""
ARG PHYSICAL_KERNEL_PROFILE=""

USER root
COPY --from=guest-base / /rootdisk/
COPY --chmod=0555 vm-builder /input/vm-builder
COPY build-plan.json package-lock.json /input/
COPY ordinary-sources/ /input/ordinary-sources/

RUN --network=none --mount=type=bind,source=.,target=/guest-build-input,readonly set -eu; \
    for ref in "$GUEST_BASE_IMAGE" "$DISK_TOOLS_IMAGE"; do \
        printf '%s\n' "$ref" | grep -Eq '^[^[:space:]@]+@sha256:[a-f0-9]{64}$'; \
    done; \
    case "$POSTGRES_MAJOR" in 17|18) ;; *) exit 1 ;; esac; \
    printf '%s  %s\n' \
        "$BUILD_PLAN_SHA256" /input/build-plan.json \
        "$PACKAGE_LOCK_SHA256" /input/package-lock.json \
        "$VM_BUILDER_SHA256" /input/vm-builder \
        "$POSTGRES_SHA256" /rootdisk/usr/local/bin/postgres | sha256sum -c -; \
    pg_version=/rootdisk/var/db/postgres/compute/PG_VERSION; \
    if [ -e "$pg_version" ] || [ -L "$pg_version" ]; then \
        printf 'Normal Guest root has pre-existing state at %s\n' "$pg_version" >&2; \
        exit 1; \
    fi; \
    mkdir /out; \
    if [ -n "$ORDINARY_GUARD_SHA256$BASE_GUARD_SHA256$LFC_SHA256" ]; then \
        for digest in "$ORDINARY_GUARD_SHA256" "$BASE_GUARD_SHA256" "$LFC_SHA256"; do \
            printf '%s\n' "$digest" | grep -Eq '^[0-9a-f]{64}$'; \
        done; \
        test "$ORDINARY_GUARD_SHA256" != "$BASE_GUARD_SHA256"; \
        src=/guest-build-input/ordinary-guard; \
        dst=/rootdisk/neonvm/bin/dsga-resource-guard; \
        lfc=/rootdisk/usr/local/lib/neon.so; \
        for file in "$src" "$dst" "$lfc"; do \
            test -f "$file"; test "$(readlink -f "$file")" = "$file"; \
        done; \
        test "$(stat -c '%u:%g:%a' "$dst")" = 0:0:4755; \
        printf '%s  %s\n' "$LFC_SHA256" "$lfc" "$BASE_GUARD_SHA256" "$dst" \
            "$ORDINARY_GUARD_SHA256" "$src" | sha256sum -c -; \
        install -m 4755 -o 0 -g 0 -- "$src" "$dst"; \
        test "$(stat -c '%u:%g:%a' "$dst")" = 0:0:4755; \
        printf '%s  %s\n' "$ORDINARY_GUARD_SHA256" "$dst" | sha256sum -c -; \
    fi; \
    /input/vm-builder --system-mode=normal-split-v3 --normal-ordinary-controls-version=2 \
        --normal-ordinary-package-lock=/input/package-lock.json \
        --normal-ordinary-package-lock-sha256="$PACKAGE_LOCK_SHA256" \
        --normal-ordinary-input-root=/input/ordinary-sources > /out/ordinary-input-readback.json; \
    set --; \
    if [ -n "$PHYSICAL_KERNEL_PROFILE" ]; then \
        test -z "$ORDINARY_GUARD_SHA256$BASE_GUARD_SHA256$LFC_SHA256"; \
        set -- "--normal-physical-kernel-profile=$PHYSICAL_KERNEL_PROFILE"; \
    fi; \
    /input/vm-builder --target-arch=linux/amd64 --system-mode=normal-split-v3 "$@" \
        --normal-manifest-root=/rootdisk --normal-build-plan=/input/build-plan.json \
        --normal-ordinary-controls-version=2 --normal-ordinary-package-lock=/input/package-lock.json \
        --normal-native-birth-version=1 --normal-native-pg-major="$POSTGRES_MAJOR" \
        --normal-native-postgres-sha256="$POSTGRES_SHA256" \
        --normal-base-image-sha="${GUEST_BASE_IMAGE##*@sha256:}"; \
    if [ -n "$ORDINARY_GUARD_SHA256" ]; then \
        printf '%s  %s\n' "$LFC_SHA256" "$lfc" "$ORDINARY_GUARD_SHA256" "$dst" | sha256sum -c -; \
    fi; \
    cp -- /rootdisk/usr/share/neon-dsga/native-build.json /out/native-build.json; \
    cp -- /rootdisk/neonvm/config/dsga-normal-system-source.json /out/dsga-normal-system-source.json; \
    truncate -s 4G /disk.raw; \
    mkfs.ext4 -q -F -L vmroot -d /rootdisk /disk.raw; \
    qemu-img convert -f raw -O qcow2 -o cluster_size=2M,lazy_refcounts=on /disk.raw /out/disk.qcow2; \
    qemu-img compare -q -f raw -F qcow2 /disk.raw /out/disk.qcow2; \
    qemu-img check -f qcow2 /out/disk.qcow2; \
    rm /disk.raw; \
    cd /out; \
    sha256sum disk.qcow2 ordinary-input-readback.json > SHA256SUMS

FROM scratch AS disk
COPY --from=disk-build /out/ /
