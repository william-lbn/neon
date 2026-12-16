"""4.0.3 SLO 测量合同：从逐 boot 配对样本重算摘要，不生成生产阈值。"""

import math
import re
from fractions import Fraction


_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}\Z")
_SHA = re.compile(r"[0-9a-f]{64}\Z")
MAX_PAIRS = 128
MAX_ACTIONS_PER_WINDOW = 4096
MAX_EXACT_INTEGER = 2**53


def _integer(value, name, minimum=1):
    if type(value) is not int or not minimum <= value <= MAX_EXACT_INTEGER:
        raise ValueError(f"Invalid SLO measurement integer: {name}")
    return value


def _number(value, name):
    if type(value) not in (int, float) or not 0 <= value <= MAX_EXACT_INTEGER or not math.isfinite(value):
        raise ValueError(f"Invalid SLO measurement number: {name}")
    return value


def _identity(value):
    keys = {"vm_uid", "compute_instance_id", "pg_boot_id"}
    if (not isinstance(value, dict) or value.keys() != keys or
            any(not isinstance(v, str) or not _ID.fullmatch(v) for v in value.values())):
        raise ValueError("SLO measurement lacks exact VM/Compute/PG boot identity")
    return value["vm_uid"], value["compute_instance_id"], value["pg_boot_id"]


def _window(value, minimum_seconds, minimum_sql, observer, resize):
    if not isinstance(value, dict):
        raise ValueError("Missing SLO comparison window")
    identity = _identity(value.get("instance"))
    start = _integer(value.get("started_at_unix_micros"), "window start")
    end = _integer(value.get("finished_at_unix_micros"), "window finish")
    if end - start < minimum_seconds * 1_000_000:
        raise ValueError("SLO observation window is incomplete or too short")
    if value.get("observer_enabled") is not observer or value.get("resize_enabled") is not resize:
        raise ValueError("SLO baseline/observer/resize conditions differ")
    conditions = value.get("initial_conditions_sha256")
    if not isinstance(conditions, str) or not _SHA.fullmatch(conditions):
        raise ValueError("Missing exact SLO initial data/resources/workload conditions")
    attempts = _integer(value.get("sql_attempts"), "SQL attempts", minimum_sql)
    successes = _integer(value.get("sql_successes"), "SQL successes", 0)
    if successes == 0 or successes > attempts:
        raise ValueError("SLO SQL successful work is unavailable or exceeds attempts")
    p99 = _number(value.get("sql_p99_ms"), "SQL P99")
    cpu = _number(value.get("sql_cpu_micros"), "SQL CPU time")
    # 对照分母为零时不能借无限/零值产生一个看似合格的比较。
    if p99 == 0 or cpu == 0:
        raise ValueError("SLO comparison requires positive measured latency and CPU")
    actions = {}
    for kind in ("grow", "shrink"):
        samples = value.get(kind + "_durations_ms")
        if (not isinstance(samples, list) or len(samples) > MAX_ACTIONS_PER_WINDOW or
                (resize and not samples) or (not resize and samples)):
            raise ValueError("SLO baseline must have no resize; treatment needs grow and shrink samples")
        actions[kind] = [_number(sample, kind + " duration") for sample in samples]
    return {"identity": identity, "start": start, "end": end, "conditions": conditions,
            "attempts": attempts, "successes": successes, "p99": p99,
            "cpu_per_success": Fraction(str(cpu)) / successes, "actions": actions}


def summarize(policy, evidence):
    summary, _ = recompute(policy, evidence)
    return summary


def recompute(policy, evidence):
    """只核测量结构和确定摘要；真实采集可信度仍由最终验收链承担。"""
    if any(type(document.get("measurement_schema_version")) is not int or
           document["measurement_schema_version"] != 2 for document in (policy, evidence)):
        raise ValueError("Production SLO requires paired measurement schema version 2")
    requirements = policy.get("measurement_requirements")
    if not isinstance(requirements, dict):
        raise ValueError("Missing calibrated SLO measurement requirements")
    majors = requirements.get("postgres_majors")
    if (not isinstance(majors, list) or not majors or
            any(type(major) is not int or major not in (17, 18) for major in majors) or
            sorted(set(majors)) != majors):
        raise ValueError("SLO PostgreSQL coverage must explicitly select PG17/18")
    minimum_boots = _integer(requirements.get("minimum_independent_boots"), "independent boots", 2)
    minimum_seconds = _integer(requirements.get("minimum_window_seconds"), "window seconds")
    minimum_sql = _integer(requirements.get("minimum_sql_attempts_per_window"), "SQL window samples")
    pairs = evidence.get("measurement_pairs")
    if not isinstance(pairs, list) or not pairs or len(pairs) > MAX_PAIRS:
        raise ValueError("Missing or oversized SLO measurement pairs")
    coverage = {major: set() for major in majors}
    seen_ids = set()
    seen_boots = set()
    boot_spans = {}
    calculated = []
    for pair in pairs:
        if not isinstance(pair, dict):
            raise ValueError("Invalid SLO measurement pair")
        pair_id = pair.get("pair_id")
        major = pair.get("postgres_major")
        if (not isinstance(pair_id, str) or not _ID.fullmatch(pair_id) or pair_id in seen_ids or
                type(major) is not int or major not in coverage):
            raise ValueError("Duplicate SLO pair or unsupported PostgreSQL coverage")
        seen_ids.add(pair_id)
        baseline = _window(pair.get("baseline"), minimum_seconds, minimum_sql, True, False)
        treatment = _window(pair.get("treatment"), minimum_seconds, minimum_sql, True, True)
        observer_off = _window(pair.get("observer_off"), minimum_seconds, minimum_sql, False, False)
        if (baseline["identity"] != treatment["identity"] or baseline["identity"] != observer_off["identity"] or
                baseline["conditions"] != treatment["conditions"] or baseline["conditions"] != observer_off["conditions"]):
            raise ValueError("SLO pair changed boot, data, initial resources or workload")
        if baseline["end"] > treatment["start"]:
            raise ValueError("SLO no-resize baseline must complete before treatment")
        windows = sorted((window["start"], window["end"]) for window in (baseline, treatment, observer_off))
        if any(left[1] > right[0] for left, right in zip(windows, windows[1:])):
            raise ValueError("SLO independent comparison windows overlap")
        if treatment["identity"] in seen_boots:
            raise ValueError("Reused SLO PG boot cannot count as an independent run")
        seen_boots.add(treatment["identity"])
        # A single postmaster must cover all three windows, including any gaps.
        # Another boot on this VM/Compute cannot run in a gap or share its samples.
        vm_uid, compute_id, _ = treatment["identity"]
        boot_spans.setdefault((vm_uid, compute_id), []).append((windows[0][0], windows[-1][1]))
        coverage[major].add(treatment["identity"])
        calculated.append({
            "sql_success_ratio": Fraction(treatment["successes"], treatment["attempts"]),
            "sql_p99_ms": treatment["p99"],
            # 两个 ratio 均为相对增量，可为负；-1 表示极限下降 100%。
            "sql_p99_regression_ratio": Fraction(str(treatment["p99"])) / Fraction(str(baseline["p99"])) - 1,
            "grow_duration_ms": max(treatment["actions"]["grow"]),
            "shrink_duration_ms": max(treatment["actions"]["shrink"]),
            "observer_cpu_overhead_ratio": baseline["cpu_per_success"] / observer_off["cpu_per_success"] - 1,
            "sql_samples": treatment["attempts"],
            "grow_samples": len(treatment["actions"]["grow"]),
            "shrink_samples": len(treatment["actions"]["shrink"]),
        })
    for spans in boot_spans.values():
        spans.sort()
        if any(left[1] > right[0] for left, right in zip(spans, spans[1:])):
            raise ValueError("SLO PG boot spans overlap on the same VM and Compute")
    if any(len(boots) < minimum_boots for boots in coverage.values()):
        raise ValueError("SLO evidence does not cover enough independent boots for every PG major")
    metrics = {name: (min if name == "sql_success_ratio" else max)(run[name] for run in calculated)
               for name in ("sql_success_ratio", "sql_p99_ms", "sql_p99_regression_ratio",
                            "grow_duration_ms", "shrink_duration_ms", "observer_cpu_overhead_ratio")}
    sql_samples = sum(run["sql_samples"] for run in calculated)
    samples = {"sql_success_ratio": sql_samples, "sql_p99_ms": sql_samples,
               "sql_p99_regression_ratio": len(calculated), "observer_cpu_overhead_ratio": len(calculated),
               "grow_duration_ms": sum(run["grow_samples"] for run in calculated),
               "shrink_duration_ms": sum(run["shrink_samples"] for run in calculated)}
    reported_metrics, reported_samples = evidence.get("metrics"), evidence.get("samples")
    if not isinstance(reported_metrics, dict) or not isinstance(reported_samples, dict):
        raise ValueError("Missing SLO reported metric summary")
    # The same numbers are used both for report consistency and the second policy check.
    metrics = {k: (v if isinstance(v, Fraction) else Fraction(str(v))) for k, v in metrics.items()}
    for name, expected in metrics.items():
        if not -1 <= expected <= MAX_EXACT_INTEGER:
            raise ValueError(f"SLO computed metric outside supported range: {name}")
        actual = reported_metrics.get(name)
        if (type(actual) not in (int, float) or not -1 <= actual <= MAX_EXACT_INTEGER or
                not math.isclose(actual, expected, rel_tol=1e-9, abs_tol=1e-9)):
            raise ValueError(f"SLO summary differs from per-boot measurements: {name}")
        if type(reported_samples.get(name)) is not int or reported_samples[name] != samples[name]:
            raise ValueError(f"SLO sample summary differs from measured windows: {name}")
    return {"measurement_schema_version": 2,
            "independent_boots": {str(major): len(boots) for major, boots in coverage.items()},
            "minimum_window_seconds": minimum_seconds, "measurement_pairs": len(calculated)}, metrics
