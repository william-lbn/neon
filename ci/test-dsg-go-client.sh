#!/usr/bin/env bash
# 显式跨仓库门禁：编译自有Autoscaling Go race测试程序，由真实Rust/PG夹具驱动。
# 不连接用户服务，不构建镜像/部署；失败即非零，不以ignored/零项代替执行。
set -euo pipefail
if [[ $# != 2 ]]; then
    echo "usage: $0 POSTGRES_INSTALL_DIR AUTOSCALING_SOURCE_DIR" >&2
    exit 2
fi
task_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
pg_install=$(cd "$1" && pwd)
go_source=$(cd "$2" && pwd)
cd "$task_root"
python3 ci/compute.py validate --source-ref index --require-pg-checkout v17
expected_sha=$(python3 - "$task_root" "$pg_install" "$go_source" <<'PY'
import json
from pathlib import Path
import subprocess
import sys
root, installed, go = map(Path, sys.argv[1:])
expected = json.loads((root / 'vendor/revisions.json').read_text())['v17'][1]
version = subprocess.check_output([str(installed / 'bin/postgres'), '--version'], text=True)
if not version.startswith('postgres (PostgreSQL) 17.') or f'({expected})' not in version:
    raise SystemExit('native Go gate binary does not match PG17 source lock')
if 'module github.com/neondatabase/autoscaling' not in (go / 'go.mod').read_text():
    raise SystemExit('unexpected Go module')
if not (go / 'pkg/dsga/compute/native_e2e_test.go').is_file():
    raise SystemExit('native Go test source is missing')
print(expected)
PY
)
task_reports=$(mktemp -d)
trap 'rm -rf "$task_reports"' EXIT
export NEON_TEST_PG_BIN="$pg_install/bin"
export NEON_TEST_DSG_EXPECTED_SHA="$expected_sha"
export NEON_TEST_DSG_GO_BIN="$task_reports/dsg_go_test"
git -C "$go_source" rev-parse HEAD
# 提交前候选可有改动，但必须公开标出参与编译的源码状态，不能只打印旧HEAD
# 就宣称执行了准确已提交版本。所有者AGENTS.md等非代码修改不混入该记录。
git -C "$go_source" status --short -- pkg/api/dsga pkg/dsga go.mod go.sum
go version
# Go 的 race 运行需要 CGO。计算和预算两包各自生成同一批的测试程序。
# 仅原脚本的临时编译目录负责二进制生命周期，私有验收原件另存。
umask 077
export NEON_TEST_DSG_GO_BUDGET_BIN="$task_reports/dsg_budget_test"
task_records=$(mktemp -d)
printf 'Native Go client private records in %s\n' "$task_records"
export CARGO_TERM_COLOR=never
export CARGO_TERM_PROGRESS_WHEN=never
(
    cd "$go_source"
    export CGO_ENABLED=1
    go list -mod=readonly -race -tags dsga_native_e2e -f '{{.ImportPath}}' ./pkg/dsga/compute ./pkg/dsga/budget > "$task_records/packages"
    go test -mod=readonly -race -tags dsga_native_e2e -c -o "$NEON_TEST_DSG_GO_BIN" ./pkg/dsga/compute
    go test -mod=readonly -race -tags dsga_native_e2e -c -o "$NEON_TEST_DSG_GO_BUDGET_BIN" ./pkg/dsga/budget
)
cargo test --locked -p compute_tools --test dsg_go_http -- --include-ignored --list > "$task_records/rust-list"
python3 -ISB - "$task_records" "$NEON_TEST_DSG_GO_BIN" "$NEON_TEST_DSG_GO_BUDGET_BIN" <<'PY'
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
sys.path.insert(0, str(Path.cwd() / "ci"))
from dsg_http_results import BUDGET, BUDGET_PACKAGE, COMPUTE, COMPUTE_PACKAGE, verify_lists

records, compute, budget = map(Path, sys.argv[1:])
def listing(binary, names, output):
    pattern = "^(" + "|".join(re.escape(name) for name in sorted(names)) + ")$"
    raw = subprocess.check_output([str(binary), "-test.list", pattern], timeout=30)
    with (records / output).open("xb") as stream:
        stream.write(raw)
    return raw

if (records / "packages").read_text().splitlines() != [COMPUTE_PACKAGE, BUDGET_PACKAGE]:
    raise SystemExit("native packages differ")
if compute.samefile(budget):
    raise SystemExit("separate native Go programs required")
with (records / "programs.json").open("x") as stream:
    json.dump({path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in (compute, budget)}, stream)
verify_lists(listing(compute, COMPUTE, "compute-list"), listing(budget, BUDGET, "budget-list"),
             (records / "rust-list").read_bytes())
PY
# 只有完整程序清单预检通过后，才运行一次真实 PG 联调。原始输出仅在本批留存。
cargo test --locked -p compute_tools --test dsg_go_http -- --include-ignored --nocapture --test-threads=1 \
    > "$task_records/run" 2>&1
python3 -ISB - "$task_records" "$NEON_TEST_DSG_GO_BIN" "$NEON_TEST_DSG_GO_BUDGET_BIN" <<'PY'
import hashlib
import json
from pathlib import Path
import sys
sys.path.insert(0, str(Path.cwd() / "ci"))
from dsg_http_results import BUDGET_PACKAGE, COMPUTE_PACKAGE, verify

records, compute, budget = map(Path, sys.argv[1:])
if (json.loads((records / "programs.json").read_bytes()) !=
        {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in (compute, budget)}):
    raise SystemExit("native Go programs changed")
keys = ("compute-list", "budget-list", "rust-list", "run")
if (records / "packages").read_text().splitlines() != [COMPUTE_PACKAGE, BUDGET_PACKAGE]:
    raise SystemExit("native packages changed")
raw = {key: (records / key).read_bytes() for key in keys}
summary = verify(*(raw[key] for key in keys))
with (records / "summary.json").open("x") as stream:
    json.dump({"checks": summary, "packages": [COMPUTE_PACKAGE, BUDGET_PACKAGE],
               "sha256": {k: hashlib.sha256(v).hexdigest() for k, v in raw.items()}},
              stream, sort_keys=True)
PY
printf '%s\n' 'Actual Go client gate passed. Rust 11, Go 10 distinct cases in 13 runs, owner loop confirmed.'
