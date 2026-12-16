#!/usr/bin/env bash
# Run on the extension builder, before packaging strips PGXS headers. No server is started.
set -euo pipefail
umask 077
export LC_ALL=C
test "$#" = 4 || { echo 'usage: VERSION PG_PREFIX NEON_OBJECT_DIR NEW_EVIDENCE' >&2; exit 2; }
case "$1" in v17|v18) version=$1 ;; *) exit 2 ;; esac
root=$(cd "$(dirname "$0")/.." && pwd -P)
cd "$root"
prefix=$(realpath -e "$2")
objects=$(realpath -e "$3")
test ! -L "$4"
out=$(realpath -m "$4")
mkdir -- "$out"
config="$prefix/bin/pg_config"
pin=$(jq -er --arg pg "$version" '.[$pg][1] | select(test("^[0-9a-f]{40}$"))' vendor/revisions.json)
test "$(jq -er --arg pg "$version" '.postgres[$pg]' ci/distribution.json)" = "$pin"
pg=$("$prefix/bin/postgres" --version)
[[ "$pg" = "postgres (PostgreSQL) ${version#v}."*"($pin)" ]]
test "$(realpath -e "$("$config" --bindir)")" = "$prefix/bin"
pgxs=$("$config" --pgxs)
headers=$("$config" --includedir-server)
[[ "$pgxs" = "$prefix"/* && "$headers" = "$prefix"/* ]]
test -s "$pgxs"
test -s "$headers/postgres.h"
"$config" --configure > "$out/configure.txt"

# check-walproposer-sync is phony and uses a fresh executable. Never trust an
# inherited dry-run/ignore-errors flag or build this as WALPROPOSER_LIB.
unset MAKEFLAGS MFLAGS MAKEOVERRIDES GNUMAKEFLAGS MAKEFILES
test "$(grep -Ec '^[[:space:]]+SYNC_CHECK\(' pgxn/neon/tests/walproposer_sync.c)" = 39
files=("$objects/walproposer.o" "$objects/neon.so")
llvm=false
if grep -q -- '--with-llvm' "$out/configure.txt"; then
    files+=("$objects/walproposer.bc")
    llvm=true
fi
installed=false
module=$("$config" --pkglibdir)/neon.so
if [[ -e "$module" ]]; then
    cmp "$objects/neon.so" "$module"
    files+=("$module")
    installed=true
fi
for file in "${files[@]}"; do
    test -s "$file"
    test ! -L "$file"
done
inputs=(pgxn/neon/{Makefile,walproposer.c,walproposer_sync.h,tests/walproposer_sync.c}
        "$config" "$pgxs" "$headers/pg_config.h" "$prefix/bin/postgres" "${files[@]}")
sha256sum "${inputs[@]}" > "$out/inputs.sha256"
rc=0
make -j1 -C "$objects" -f "$root/pgxn/neon/Makefile" PG_CONFIG="$config" \
    check-walproposer-sync > "$out/check.log" 2>&1 || rc=$?
printf '%s\n' "$rc" > "$out/check.exit"
if (( rc )); then cat "$out/check.log" >&2; exit "$rc"; fi
sha256sum --check --status "$out/inputs.sha256"
hash() { sha256sum "$1" | cut -d' ' -f1; }
manifest=$(hash "$out/inputs.sha256")
log=$(hash "$out/check.log")
object=$(hash "$objects/walproposer.o")
extension=$(hash "$objects/neon.so")
jq -nce --arg pg "$version" --arg pin "$pin" --argjson llvm "$llvm" \
    --argjson installed "$installed" --arg manifest "$manifest" --arg log "$log" \
    --arg object "$object" --arg extension "$extension" \
    '{state:"PGXS_WAL_CHECK_PASSED",pg:$pg,pin:$pin,checks:39,llvm:$llvm,
      installedVerified:$installed,manifestSHA256:$manifest,
      logSHA256:$log,objectSHA256:$object,extensionSHA256:$extension}' | tee "$out/result.json"
