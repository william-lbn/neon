"""Build v17's static WAL proposer from scratch, then bind and run its Rust tests."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
LIB = ROOT / "build/walproposer-lib"  # also hard-coded by libs/walproposer/build.rs
PREFIX = "walproposer::tests::"
EXPECTED = sorted(PREFIX + name for name in (
    "test_simple_sync_safekeepers",
    "test_sync_when_truncate_is_behind",
    "test_sync_empty_bootstrap_stops_after_vote",
    "test_sync_flush_without_commit_still_waits",
    "test_sync_rejects_stale_vote",
    "test_sync_rejects_stale_commit_ack",
    "test_sync_rejects_wrong_generation_ack",
))


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def sha(path):
    require(path.is_file() and not path.is_symlink() and path.stat().st_size, "missing file " + path.name)
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1048576), b""):
            h.update(chunk)
    return h.hexdigest()


def summary(text):
    lines = [line for line in text.splitlines() if line]
    require(lines[:1] == ["running 7 tests"], "Rust count")
    require(sorted(lines[1:-1]) == ["test " + name + " ... ok" for name in EXPECTED], "Rust results")
    match = re.fullmatch(r"test result: ok\. 7 passed; 0 failed; 0 ignored; 0 measured; "
                         r"(\d+) filtered out; finished in [0-9]+(?:\.[0-9]+)?s", lines[-1])
    require(match, "Rust summary")
    return int(match[1])


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: PG_INSTALL_PARENT NEW_EVIDENCE")
    os.umask(0o077)
    installed = Path(sys.argv[1]).resolve(strict=True)
    out = Path(sys.argv[2]).absolute()
    out.mkdir(parents=True)
    require(out.resolve() == out and LIB.parent.resolve() == LIB.parent, "isolated directories")
    require(not LIB.exists() and not LIB.is_symlink(), "previous static build")
    # PGXS uses VPATH. Source-side extension objects must never satisfy a static prerequisite.
    objs = ("walproposer.o", "neon_utils.o", "walproposer_compat.o")
    require(not any(os.path.lexists(ROOT / "pgxn/neon" / obj) for obj in objs), "in-tree objects")
    env = os.environ.copy()
    for key in ("MAKEFLAGS", "MFLAGS", "MAKEOVERRIDES", "GNUMAKEFLAGS", "MAKEFILES", "PG_INSTALL_CACHED"):
        env.pop(key, None)
    jobs = int(env.get("CARGO_BUILD_JOBS", "2"))
    require(jobs > 0, "compiler jobs")
    env.update(LC_ALL="C", POSTGRES_INSTALL_DIR=str(installed), CARGO_TARGET_DIR=str(out / "target"),
               CARGO_INCREMENTAL="0", CARGO_PROFILE_TEST_DEBUG="0", CARGO_BUILD_JOBS=str(min(jobs, 2)),
               CARGO_TERM_COLOR="never", CARGO_TERM_PROGRESS_WHEN="never", RUST_BACKTRACE="0")
    sources = ("Makefile", "Cargo.lock", "Cargo.toml", "pgxn/neon/Makefile",
               "pgxn/neon/walproposer.c", "pgxn/neon/walproposer_sync.h",
               "libs/walproposer/build.rs", "libs/postgres_ffi/build.rs",
               "libs/walproposer/src/walproposer.rs")
    files = {name: sha(ROOT / name) for name in sources}

    def run(name, *cmd, timeout=90):
        target = out / (name + ".stdout")
        errors = out / (name + ".stderr")
        with target.open("xb") as stdout, errors.open("xb") as stderr:
            code = subprocess.run(cmd, env=env, cwd=ROOT, stdout=stdout, stderr=stderr, timeout=timeout).returncode
        (out / (name + ".exit")).write_text(str(code) + "\n")
        if code:
            raise SystemExit(f"{name} failed with code {code}")
        return target.read_text()

    pin = json.loads((ROOT / "ci/distribution.json").read_bytes())["postgres"]
    revisions = json.loads((ROOT / "vendor/revisions.json").read_bytes())
    # postgres_ffi builds five bindings even though only v17 is linked.
    for number in range(14, 19):
        pg = f"v{number}"
        require(re.fullmatch("[0-9a-f]{40}", pin[pg]) and revisions[pg][1] == pin[pg], "PG pin")
        prefix = installed / pg
        config = prefix / "bin/pg_config"
        if config.exists():
            headers = Path(run(pg, config, "--includedir-server").strip())
            require(headers.is_absolute() and prefix.resolve() in headers.resolve().parents, "PG headers")
        else:
            require(number != 17, "v17 PGXS")
            headers = prefix / "include/postgresql/server"
        header = headers / "pg_config.h"
        require(re.search(r'^#define PG_VERSION "' + str(number) + r'\.[^"]* \(' + pin[pg] + r'\)"$',
                          header.read_text(), re.M), pg + " header lock")
        files[pg] = sha(header)
    pg17 = run("postgres", installed / "v17/bin/postgres", "--version").strip()
    require(pg17.startswith("postgres (PostgreSQL) 17.") and pg17.endswith("(" + pin["v17"] + ")"),
            "v17 native version")
    require(run("rustc", "rustc", "--version").startswith("rustc 1.88.0 "), "Rust toolchain")
    for name in ("libpgport.a", "libpgcommon.a"):
        files["input-" + name] = sha(installed / "v17/lib" / name)
    run("native", "make", "-j1", "walproposer-lib-ci", "BUILD_DIR=" + str(ROOT / "build"),
        "POSTGRES_INSTALL_DIR=" + str(installed), timeout=300)
    archives = ("libwalproposer.a", "libpgport.a", "libpgcommon.a")
    for name in archives:
        files[name] = sha(LIB / name)
    require(run("members", "ar", "t", LIB / archives[0]).splitlines() == list(objs), "native objects")
    for obj in objs:
        files[obj] = sha(LIB / obj)
        member = subprocess.check_output(["ar", "p", LIB / archives[0], obj], env=env, cwd=ROOT, timeout=30)
        require(hashlib.sha256(member).hexdigest() == files[obj], "archive object differs")
    # Keep CI's locked dependency policy. On 118 the environment is offline and
    # --offline is explicit as well. Never reuse a test executable or target tree.
    flags = [] if env.get("CARGO_NET_OFFLINE", "true") == "false" else ["--offline"]
    report = run("build", "cargo", "test", "--locked", *flags, "-p", "walproposer", "--lib",
                 "--no-run", "--message-format=json-render-diagnostics", timeout=2400)
    executables = []
    for item in map(json.loads, report.splitlines()):
        if item["reason"] != "compiler-artifact" or not item.get("executable"):
            continue
        require(item["target"]["name"] == "walproposer" and item["target"]["kind"] == ["lib"]
                and item["profile"]["test"] and not item["fresh"], "Cargo test target")
        executables.append(Path(item["executable"]))
    require(len(executables) == 1, "Cargo binary count")
    binary = executables[0]
    require(binary.resolve() == binary and binary.parent == out / "target/debug/deps"
            and re.fullmatch("walproposer-[0-9a-f]{16}", binary.name), "test binary path")
    files["binary"] = sha(binary)
    cmd = (binary, PREFIX, "--color=never", "--format=pretty")
    listing = run("list", *cmd, "--include-ignored", "--list")
    rows = [row for row in listing.splitlines() if row]
    require(rows[-1:] == ["7 tests, 0 benchmarks"]
            and sorted(rows[:-1]) == [name + ": test" for name in EXPECTED], "Rust test list")
    # Default mode reports ignored methods instead of silently forcing them to pass.
    filtered = summary(run("run", *cmd, "--test-threads=1"))
    require(files["binary"] == sha(binary) and all(files[a] == sha(LIB / a) for a in archives), "changed build")
    require(all(files[name] == sha(ROOT / name) for name in sources), "changed source")
    for name in ["list.stdout", "run.stdout", "build.stdout"]:
        files[name] = sha(out / name)
    result = dict(state="V17_WAL_STATIC_TESTS_PASSED", tests=EXPECTED, passed=len(EXPECTED),
                  filtered=filtered, pins=pin, sha256=files)
    text = json.dumps(result, sort_keys=True)
    with (out / "result.json").open("x") as stream:
        stream.write(text + "\n")
    print(text, flush=True)


if __name__ == "__main__":
    main()
