# 最终 OCI 保留锁定内核，并只叠加已验证的 Guest 磁盘。
ARG BOOT_KERNEL_IMAGE
FROM ${BOOT_KERNEL_IMAGE} AS kernel-tools
FROM kernel-tools

# init-kernel 仍以 36:34 运行。根盘 init 要移动文件、变更属主并开启转发。
USER 0:0
# 上一阶段的 /bin/cp 是锁定的 BusyBox。各入口通过 argv[0] 选择命令。
COPY --from=kernel-tools --chown=0:0 --chmod=0555 /bin/cp /bin/sh
COPY --from=kernel-tools --chown=0:0 --chmod=0555 /bin/cp /bin/mv
COPY --from=kernel-tools --chown=0:0 --chmod=0555 /bin/cp /bin/chown
COPY --from=kernel-tools --chown=0:0 --chmod=0555 /bin/cp /bin/sysctl

ARG NEON_SOURCE
ARG AUTOSCALING_SOURCE
ARG POSTGRES_SOURCE
ARG POSTGRES_MAJOR
ARG ORDINARY_PACKAGE_LOCK_SHA256

COPY --chown=0:0 --chmod=0644 disk.qcow2 /disk.qcow2
LABEL org.opencontainers.image.revision="${NEON_SOURCE}" \
      io.neon.pg.major="${POSTGRES_MAJOR}" \
      io.neon.pg.source="${POSTGRES_SOURCE}" \
      io.neon.guest.autoscaling.source="${AUTOSCALING_SOURCE}" \
      io.neon.ordinary.package-lock.sha256="${ORDINARY_PACKAGE_LOCK_SHA256}"
