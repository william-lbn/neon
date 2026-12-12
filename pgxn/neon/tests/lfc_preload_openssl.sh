#!/bin/bash
# Run inside an isolated release PG build container as an unprivileged user.
# Requires generated communicator/communicator_bindings.h, PG binaries in
# PATH, and disposable /tmp storage for the Unix socket and test database.
set -euo pipefail
umask 077
test "$(id -u)" != 0
pg_config --configure | grep -q -- --with-openssl
pg_config --version
src=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d /tmp/lfc-preload.XXXXXXXX)
cd "$work"
ulimit -c 0
unset NEON_DSGA_PREWARM_ENVELOPE_V1 NEON_DSGA_PREWARM_SOURCE_V1 NEON_DSGA_CACHE_ALLOCATION_CONTROL_V1
cc -fPIC -shared -Werror=implicit-function-declaration -I"$(pg_config --includedir-server)" -I"$(pg_config --includedir)" -I"$src" \
    -DNEON_LFC_PREWARM_LIBRARY="\"$work/probe.so\"" \
    "$src/tests/lfc_pg_probe.c" "$src/hll.c" "$src/neon_utils.c" "$src/dsg_control.c" -lcurl -lm -o probe.so
initdb --no-sync -D data -U dsga_unit -A trust >init.log
trap 'if pg_ctl -D data status >/dev/null 2>&1; then pg_ctl -D data -w -m fast stop; fi' EXIT
cat >>data/postgresql.conf <<CONF
listen_addresses=''
unix_socket_directories='$work'
shared_preload_libraries='$work/probe.so'
shared_buffers='2MB'
neon.max_file_cache_size=0
CONF
start() {
    if ! pg_ctl -D data -l "$work/server.log" -w -t 30 start; then
        tail -20 server.log
        return 1
    fi
}
sql() { psql -XAtq -v ON_ERROR_STOP=1 -h "$work" -U dsga_unit -d postgres -c "$1"; }
stop() { pg_ctl -D data -w -m fast stop; }
start
test "$(sql "SELECT setting FROM pg_settings WHERE name='neon.max_file_cache_size'")" = 0
stop
echo ordinary-pass
cat >>data/postgresql.conf <<CONF
neon.max_file_cache_size=32
neon.file_cache_size_limit=0
CONF
export NEON_DSGA_CACHE_ALLOCATION_CONTROL_V1=enabled-v1
for wire in v1:0:0:0:0:0:0:0:0:0:0:0 v1:1:67108864:67108864:65536:65536:65536:1:16:100000:1000:5000; do
    hash=$(printf %s "$wire" | sha256sum | cut -d' ' -f1)
    export NEON_DSGA_PREWARM_ENVELOPE_V1="$wire"
    export NEON_DSGA_PREWARM_SOURCE_V1="v1:$(printf '%064d:%064d:%064d' 1 2 3):$hash"
    start
    test "$(sql "SELECT setting FROM pg_settings WHERE name='neon.max_file_cache_size'")" = 32
    test "$(sql "SELECT setting FROM pg_settings WHERE name='neon.file_cache_size_limit'")" = 0
    test "$(sql "SELECT pg_size_bytes(current_setting('shared_buffers'))")" = 2097152
    sql "CREATE OR REPLACE FUNCTION test_cold_lfc(boolean) RETURNS boolean AS '$work/probe.so', 'lfc_test_managed_cold' LANGUAGE C"
    enabled=false
    if [[ $wire == v1:1:* ]]; then enabled=true; fi
    test "$(sql "SELECT test_cold_lfc($enabled)")" = t
    stop
    echo "managed-pass $wire"
done
export NEON_DSGA_PREWARM_SOURCE_V1="v1:$(printf '%064d:%064d:%064d:%064d' 1 2 3 4)"
if pg_ctl -D data -l "$work/rejected.log" -w -t 30 start; then exit 1; fi
grep -F 'original prewarm envelope wire digest differs' rejected.log
echo mismatched-envelope-rejected
