# Reuse the locked ordinary Guest system carrier and install this release's executables.
ARG CARRIER_IMAGE
ARG COMPUTE_IMAGE
ARG DAEMON_IMAGE
FROM ${COMPUTE_IMAGE} AS compute
FROM ${DAEMON_IMAGE} AS daemon
FROM ${CARRIER_IMAGE}

ARG CARRIER_IMAGE
ARG COMPUTE_IMAGE
ARG DAEMON_IMAGE
ARG NEON_SOURCE
ARG AUTOSCALING_SOURCE
ARG POSTGRES_SOURCE
ARG POSTGRES_MAJOR
ARG ORDINARY_PACKAGE_LOCK_SHA256

USER root
SHELL ["/neonvm/bin/busybox", "sh", "-c"]
RUN --network=none set -eu; \
    for path in /var/db/postgres/compute/PG_VERSION /run/neon-dsga/vmstart.allowed \
                /neonvm/config/dsga-normal-system-source.json; do \
        if [ -e "$path" ] || [ -L "$path" ]; then \
            printf 'Ordinary Guest carrier has pre-existing state at %s\n' "$path" >&2; \
            exit 1; \
        fi; \
    done; \
    seed=/usr/share/neon-dsga/native-build.json; \
    test -f "$seed"; \
    test ! -L "$seed"; \
    /neonvm/bin/busybox rm -rf /usr/local
# A stale core must not be merged with the libraries of this release.
RUN --network=none set -eu; \
    case "$POSTGRES_MAJOR" in 17|18) ;; *) exit 1 ;; esac; \
    bb=/neonvm/bin/busybox; \
    sys=/usr/lib/x86_64-linux-gnu; \
    for p in /usr /etc; do \
        test -d "$p"; test ! -L "$p"; \
    done; \
    for p in /usr/lib "$sys"; do \
        test ! -L "$p"; \
        if [ ! -e "$p" ]; then "$bb" mkdir -m 0755 "$p"; fi; \
        test -d "$p"; \
    done; \
    for p in "$sys/neon-pg17-core" "$sys/neon-pg18-core" /etc/ld.so.cache /etc/ld.so.preload; do \
        test ! -e "$p"; test ! -L "$p"; \
    done; \
    for p in /lib "$sys" /lib/x86_64-linux-gnu /usr/lib /lib64 /usr/lib64; do \
        test ! -e "$p/glibc-hwcaps"; test ! -L "$p/glibc-hwcaps"; \
    done; \
    "$bb" mkdir -m 0755 "$sys/neon-pg${POSTGRES_MAJOR}-core"
# The Builder independently reads the root and replaces the original NativeBirth seed.
# /usr/local belongs to the exact runtime image for the selected PG major.
# The old carrier contributes the locked ordinary system and launcher only.
COPY --chown=0:0 --from=compute /usr/local/ /usr/local/
# Both audited carriers already ship one libpq.so.5. Match its major and immutable
# carrier digest before replacing it in this layer. Reject any second collision.
# Keep the immutable copies outside /usr/local, just like the Compute image.
# COPY of a symlink as the last source component can dereference it. Recreate
# each absolute alias by name, then verify the first hit with the Guest order.
COPY --chown=0:0 --from=compute /usr/lib/x86_64-linux-gnu/neon-pg${POSTGRES_MAJOR}-core/ /usr/lib/x86_64-linux-gnu/neon-pg${POSTGRES_MAJOR}-core/
RUN --network=none set -eu; \
    bb=/neonvm/bin/busybox; \
    sys=/usr/lib/x86_64-linux-gnu; \
    core="$sys/neon-pg${POSTGRES_MAJOR}-core"; \
    early=/lib/x86_64-linux-gnu; \
    test -d "$core"; test ! -L "$core"; \
    test "$("$bb" stat -c '%u:%g:%a' "$core")" = 0:0:755; \
    test "$("$bb" readlink -f /usr/local/lib)" = /usr/local/lib; \
    for copy in "$core"/* "$core"/.[!.]* "$core"/..?*; do \
        if [ ! -e "$copy" ] && [ ! -L "$copy" ]; then continue; fi; \
        name=${copy##*/}; \
        case "$name" in *[!a-zA-Z0-9_.+-]*) exit 1 ;; lib*.so*) ;; *) exit 1 ;; esac; \
        test -f "$copy"; test ! -L "$copy"; \
        test "$("$bb" stat -c '%u:%g:%a:%h' "$copy")" = 0:0:644:1; \
        test -f "/usr/local/lib/$name"; \
    done; \
    replaced=0; \
    for file in /usr/local/lib/lib*.so*; do \
        name=${file##*/}; \
        case "$name" in *[!a-zA-Z0-9_.+-]*) exit 1 ;; esac; \
        src=$("$bb" readlink -f "$file"); \
        test "${src%/*}" = /usr/local/lib; \
        test -f "$core/$name"; \
        "$bb" cmp "$src" "$core/$name"; \
        for dir in "$sys" "$early"; do \
            link="$dir/$name"; \
            if [ "$dir" = "$early" ]; then \
                if [ ! -e "$link" ] && [ ! -L "$link" ]; then continue; fi; \
                resolved=$("$bb" readlink -f "$dir"); \
                if [ "$resolved" = "$sys" ]; then continue; fi; \
                test "$resolved" = "$early"; \
            fi; \
            if [ -e "$link" ] || [ -L "$link" ]; then \
                test "$name" = libpq.so.5; test -f "$link"; test "$replaced" = 0; \
                case "$CARRIER_IMAGE" in ?*@sha256:*) ;; *) exit 1 ;; esac; \
                case "$POSTGRES_MAJOR:${CARRIER_IMAGE#*@}" in \
                    17:sha256:a66ce8936bc3b9e50f7360e10f6c8a1a6c55b92e0e6ad2dc6184d61d5b639fd3|\
                    18:sha256:7e1eacf587249fe2f651bfa8be0409384324af46e97f43241ff72108e0c01a48) ;; \
                    *) exit 1 ;; \
                esac; \
                replaced=1; \
                "$bb" rm -f "$link"; \
            fi; \
            "$bb" ln -s "$core/$name" "$link"; \
            test "$("$bb" readlink "$link")" = "$core/$name"; \
        done; \
        hit=; \
        for dir in "$early" "$sys" /lib /usr/lib; do \
            if [ -e "$dir/$name" ] || [ -L "$dir/$name" ]; then \
                hit=$("$bb" readlink -f "$dir/$name"); break; \
            fi; \
        done; \
        test "$hit" = "$core/$name"; \
    done; \
    for dir in /neonvm /neonvm/config; do \
        test -d "$dir"; test ! -L "$dir"; \
    done; \
    metrics=/neonvm/config/vector.yaml; \
    test ! -L "$metrics"; \
    if [ -e "$metrics" ]; then \
        test -f "$metrics"; test "$("$bb" stat -c '%u:%g:%h' "$metrics")" = 0:0:1; \
    fi; \
    clock=/neonvm/config/chrony.conf; \
    test ! -L "$clock"; \
    if [ -e "$clock" ]; then \
        test -f "$clock"; test "$("$bb" stat -c '%u:%g:%h' "$clock")" = 0:0:1; \
    fi; \
    test -f "$core/libpq.so.5"
COPY --chown=0:0 --chmod=0755 --from=daemon /neonvmd /neonvm/bin/neonvmd
COPY --chown=0:0 --chmod=4755 --from=daemon /dsga-resource-guard /neonvm/bin/dsga-resource-guard
COPY --chown=0:0 --chmod=0644 chrony.conf /neonvm/config/chrony.conf
COPY --chown=0:0 --chmod=0644 vector.yaml /neonvm/config/vector.yaml

LABEL org.opencontainers.image.revision="${NEON_SOURCE}" \
      io.neon.pg.major="${POSTGRES_MAJOR}" \
      io.neon.pg.source="${POSTGRES_SOURCE}" \
      io.neon.guest.autoscaling.source="${AUTOSCALING_SOURCE}" \
      io.neon.ordinary.package-lock.sha256="${ORDINARY_PACKAGE_LOCK_SHA256}" \
      io.neon.guest.carrier="${CARRIER_IMAGE}" \
      io.neon.guest.compute="${COMPUTE_IMAGE}" \
      io.neon.guest.daemon="${DAEMON_IMAGE}"
