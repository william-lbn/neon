#!/usr/bin/env bash
# 在前序完整Neon安装后的独立PG临时集群运行SDK闭环。原生集群用例默认ignored，
# 这里显式include-ignored并核对每个目标的全部列举名、通过名和退出码，防止零测试或未执行成为绿色门禁。
# 只使用宿主PG，不构建镜像、不部署、不接入用户已有数据库。
set -euo pipefail
if [[ $# != 1 ]]; then
    echo "usage: $0 POSTGRES_INSTALL_DIR" >&2
    exit 2
fi
task_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
pg_install=$(cd "$1" && pwd)
cd "$task_root"
python3 ci/compute.py validate --source-ref index --require-pg-checkout v17
expected_sha=$(python3 - "$task_root" "$pg_install" <<'PY'
import json
from pathlib import Path
import subprocess
import sys
root, installed = map(Path, sys.argv[1:])
expected = json.loads((root / 'vendor/revisions.json').read_text())['v17'][1]
version = subprocess.check_output([str(installed / 'bin/postgres'), '--version'], text=True)
if not version.startswith('postgres (PostgreSQL) 17.') or f'({expected})' not in version:
    raise SystemExit('SDK test binary does not match PG17 source lock')
print(expected)
PY
)
export NEON_TEST_PG_BIN="$pg_install/bin"
export NEON_TEST_DSG_EXPECTED_SHA="$expected_sha"
# 每个目标独占自己的原件。保留失败现场，命令行只报告目录和验收结果。
umask 077
task_reports=$(mktemp -d)
printf 'Rust client private records in %s\n' "$task_reports"
export CARGO_TERM_COLOR=never
export CARGO_TERM_PROGRESS_WHEN=never
record_client() {
    local task_output=$1 status=0
    shift
    # 直接保存 Cargo 进程的真实退出码。不得用 tee 的成功掩盖测试失败。
    "$@" > "$task_output.log" 2>&1 || status=$?
    printf '%s\n' "$status" > "$task_output.exit"
    return "$status"
}
run_suite() {
    local task_package=$1 task_suite=$2
    local folder="$task_reports/$task_suite"
    local -a client=(cargo test --locked --color=never -p "$task_package" --features compute_api/postgres-client --test "$task_suite")
    mkdir -m 0700 -- "$folder"
    record_client "$folder/list" "${client[@]}" -- --include-ignored --list --color=never
    python3 -IBS ci/dsg_rust_client_results.py list "$task_reports" "$task_package" "$task_suite"
    record_client "$folder/run" "${client[@]}" -- --include-ignored --nocapture --test-threads=1 --color=never
    python3 -IBS ci/dsg_rust_client_results.py run "$task_reports" "$task_package" "$task_suite"
}
# 完整SDK原生集群，以及Compute真实Router（含普通认证门禁和原生HTTP链路），
# 分别校验非零/全量。不能只执行普通认证项而让原生HTTP/冻结契约集成保持ignored。
run_suite compute_api dsg_admission
run_suite compute_api dsg_admission_lease
run_suite compute_api dsg_admission_continuation
run_suite compute_api dsg_admission_continuation_native
run_suite compute_api dsg_shared_cost
run_suite compute_api dsg_postgres_client
run_suite compute_tools dsg_http
python3 -IBS ci/dsg_rust_client_results.py final "$task_reports"
