import hashlib
import copy
import json
from pathlib import Path
import tempfile
import unittest

import slo_acceptance as slo


VERSION = "0.2.0-dsga.12345.1.amd64"
DIGEST = "1" * 64


class SloAcceptanceTests(unittest.TestCase):
    def setUp(self):
        scope = {"release": VERSION, "profile": "fixture-7gi", "workload": "fixture-abba"}
        self.policy = {
            "calibration_status": "CALIBRATED", "scope": scope,
            "metrics": {key: 1 for key in slo.LIMITS},
            "required_samples": {name: 2 for name in slo.LIMITS.values()},
            "hard_assertions": sorted(slo.REQUIRED_ASSERTIONS),
        }
        self.evidence = {
            "scope": dict(scope), "distribution_manifest_sha256": DIGEST,
            "metrics": {name: .8 for name in slo.LIMITS.values()},
            "samples": {name: 8 for name in slo.LIMITS.values()},
            "hard_assertions": dict.fromkeys(slo.REQUIRED_ASSERTIONS, True),
        }
        self.evidence["metrics"]["sql_success_ratio"] = 1
        self.policy.update(measurement_schema_version=2, measurement_requirements={
            "postgres_majors": [17, 18], "minimum_independent_boots": 2,
            "minimum_window_seconds": 60, "minimum_sql_attempts_per_window": 8,
        })
        self.evidence.update(measurement_schema_version=2, measurement_pairs=[])
        for major in [17, 18]:
            for boot in range(2):
                instance = {"vm_uid": f"vm{major}-{boot}", "compute_instance_id": f"compute{major}-{boot}",
                            "pg_boot_id": f"boot{major}-{boot}"}

                def window(offset, observer, resize):
                    return {
                        "instance": dict(instance), "initial_conditions_sha256": "2" * 64,
                        "started_at_unix_micros": 1_000_000 + offset * 60_000_000,
                        "finished_at_unix_micros": 1_000_000 + (offset + 1) * 60_000_000,
                        "observer_enabled": observer, "resize_enabled": resize,
                        "sql_attempts": 8, "sql_successes": 8,
                        "sql_p99_ms": .8 if resize else 1,
                        "sql_cpu_micros": 1_440_000 if observer else 800_000,
                        "grow_durations_ms": [.8, .8] if resize else [],
                        "shrink_durations_ms": [.8, .8] if resize else [],
                    }

                self.evidence["measurement_pairs"].append({"pair_id": f"pair{major}-{boot}",
                    "postgres_major": major, "observer_off": window(0, False, False),
                    "baseline": window(1, True, False), "treatment": window(2, True, True)})
        self.evidence["metrics"]["sql_p99_regression_ratio"] = -.2
        self.evidence["samples"].update(sql_success_ratio=32, sql_p99_ms=32,
                                         sql_p99_regression_ratio=4, observer_cpu_overhead_ratio=4)

    def evaluate(self):
        return slo.evaluate(self.policy, self.evidence, VERSION, DIGEST)

    def test_calibrated_exact_qualified_measurement(self):
        report = self.evaluate()
        self.assertTrue(report["slo_passed"])
        self.assertEqual(report["metrics"]["sql_p99_ms"], {"measured": .8, "threshold": 1, "samples": 32})
        self.assertEqual(report["measurements"]["independent_boots"], {"17": 2, "18": 2})
        self.assertEqual(report["distribution_manifest_sha256"], DIGEST)

    def test_unmeasured_or_invalid_threshold_rejected(self):
        self.policy["calibration_status"] = "NOT_MEASURED"
        with self.assertRaisesRegex(ValueError, "not calibrated"):
            self.evaluate()
        self.policy["calibration_status"] = "CALIBRATED"
        for invalid in (None, False, float("nan"), -1):
            with self.subTest(invalid=invalid):
                self.policy["metrics"]["sql_p99_ms_max"] = invalid
                with self.assertRaisesRegex(ValueError, "sql_p99_ms"):
                    self.evaluate()

    def test_failed_hard_fact_or_incomplete_samples_rejected(self):
        self.evidence["hard_assertions"]["actual_normal_lowered"] = False
        with self.assertRaisesRegex(ValueError, "actual_normal_lowered"):
            self.evaluate()
        self.evidence["hard_assertions"]["actual_normal_lowered"] = True
        self.evidence["samples"]["shrink_duration_ms"] = 1
        with self.assertRaisesRegex(ValueError, "samples for shrink_duration_ms"):
            self.evaluate()

    def test_different_profile_or_candidate_bytes_rejected(self):
        self.evidence["scope"]["profile"] = "another-profile"
        with self.assertRaisesRegex(ValueError, "exact release"):
            self.evaluate()
        self.evidence["scope"]["profile"] = self.policy["scope"]["profile"]
        self.evidence["distribution_manifest_sha256"] = "2" * 64
        with self.assertRaisesRegex(ValueError, "exact release"):
            self.evaluate()

    def test_both_lower_and_upper_measured_thresholds_are_enforced(self):
        self.evidence["metrics"]["sql_success_ratio"] = .99
        with self.assertRaisesRegex(ValueError, "threshold failed for sql_success_ratio"):
            self.evaluate()
        self.evidence["metrics"]["sql_success_ratio"] = 1
        self.evidence["metrics"]["sql_p99_ms"] = 1.01
        with self.assertRaisesRegex(ValueError, "threshold failed for sql_p99_ms"):
            self.evaluate()

    def test_disk_inputs_bind_raw_distribution_and_reject_duplicate_keys(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            manifest = root / "manifest.json"
            manifest.write_text(json.dumps({"version": VERSION})+"\n")
            policy, evidence = root / "policy.json", root / "evidence.json"
            policy.write_text(json.dumps(self.policy))
            self.evidence["distribution_manifest_sha256"] = hashlib.sha256(manifest.read_bytes()).hexdigest()
            evidence.write_text(json.dumps(self.evidence))
            self.assertTrue(slo.verify(policy, evidence, manifest)["slo_passed"])
            manifest.write_text('{"version": "old", "version": "'+VERSION+'"}')
            with self.assertRaisesRegex(ValueError, "Duplicate JSON key version"):
                slo.verify(policy, evidence, manifest)

    def test_paired_measurement_contract_cannot_be_skipped(self):
        for document, field in [(self.policy, "measurement_schema_version"),
                                (self.evidence, "measurement_schema_version"),
                                (self.policy, "measurement_requirements"),
                                (self.evidence, "measurement_pairs")]:
            with self.subTest(field=field):
                original = document.pop(field)
                with self.assertRaises(ValueError):
                    self.evaluate()
                document[field] = original

    def test_missing_major_or_reused_boot_cannot_satisfy_independence(self):
        original = copy.deepcopy(self.evidence)
        self.evidence["measurement_pairs"] = self.evidence["measurement_pairs"][:2]
        with self.assertRaisesRegex(ValueError, "every PG major"):
            self.evaluate()
        self.evidence = original
        for lane in ["baseline", "treatment", "observer_off"]:
            self.evidence["measurement_pairs"][1][lane]["instance"] = dict(
                self.evidence["measurement_pairs"][0][lane]["instance"])
        with self.assertRaisesRegex(ValueError, "Reused SLO PG boot"):
            self.evaluate()

    def test_drifted_or_short_comparison_windows_rejected(self):
        original = copy.deepcopy(self.evidence)
        cases = {
            "conditions": lambda p: p["baseline"].update(initial_conditions_sha256="3" * 64),
            "boot": lambda p: p["baseline"]["instance"].update(pg_boot_id="other"),
            "resize-baseline": lambda p: p["baseline"].update(resize_enabled=True),
            "observer": lambda p: p["observer_off"].update(observer_enabled=True),
            "short-window": lambda p: p["treatment"].update(finished_at_unix_micros=122_000_000),
            "overlap": lambda p: p["baseline"].update(finished_at_unix_micros=130_000_000),
            "no-grow": lambda p: p["treatment"].update(grow_durations_ms=[]),
            "baseline-actions": lambda p: p["baseline"].update(shrink_durations_ms=[0]),
            "zero-comparison": lambda p: p["baseline"].update(sql_p99_ms=0),
            "zero-cpu": lambda p: p["observer_off"].update(sql_cpu_micros=0),
            "sql-coverage": lambda p: p["treatment"].update(sql_attempts=7),
        }
        for name, change in cases.items():
            with self.subTest(name=name):
                self.evidence = copy.deepcopy(original)
                change(self.evidence["measurement_pairs"][0])
                with self.assertRaises(ValueError):
                    self.evaluate()

    def test_report_cannot_hide_a_bad_boot_or_invent_sample_counts(self):
        self.evidence["measurement_pairs"][0]["treatment"]["sql_p99_ms"] = 2
        with self.assertRaisesRegex(ValueError, "summary differs"):
            self.evaluate()
        self.evidence["measurement_pairs"][0]["treatment"]["sql_p99_ms"] = .8
        self.evidence["samples"]["sql_p99_regression_ratio"] = 100
        with self.assertRaisesRegex(ValueError, "sample summary differs"):
            self.evaluate()

    def test_measurement_limits_and_numeric_types_rejected(self):
        for value in [None, False, 1, 2.0, 129]:
            with self.subTest(value=value):
                self.policy["measurement_requirements"]["minimum_independent_boots"] = value
                with self.assertRaises(ValueError):
                    self.evaluate()

    def test_json_is_bounded_and_nonfinite_is_not_a_json_measurement(self):
        for raw in ['{"unrelated":NaN}', '{"unrelated":Infinity}', ' ' * (slo.MAX_DOCUMENT_BYTES + 1)]:
            with self.assertRaises(ValueError):
                slo._json(raw)
        for value in [True, 2.0, "2", 3]:
            with self.subTest(value=value):
                self.policy["measurement_schema_version"] = value
                with self.assertRaisesRegex(ValueError, "schema version 2"):
                    self.evaluate()

    def test_same_instance_cannot_count_for_two_postgres_majors(self):
        pairs = self.evidence["measurement_pairs"]
        for lane in ("observer_off", "baseline", "treatment"):
            pairs[2][lane]["instance"] = dict(pairs[0][lane]["instance"])
        with self.assertRaisesRegex(ValueError, "Reused SLO PG boot"):
            self.evaluate()

    def test_boot_labels_are_local_to_the_original_instance(self):
        for pair in self.evidence["measurement_pairs"]:
            for lane in ("observer_off", "baseline", "treatment"):
                pair[lane]["instance"]["pg_boot_id"] = "first"
        self.assertEqual(self.evaluate()["measurements"]["independent_boots"], {"17": 2, "18": 2})

    def test_report_rounding_cannot_hide_latency_violation(self):
        self.policy["metrics"]["sql_p99_ms_max"] = .8
        self.evidence["measurement_pairs"][0]["treatment"]["sql_p99_ms"] = .8000000001
        with self.assertRaisesRegex(ValueError, "threshold failed for sql_p99_ms"):
            self.evaluate()

    def test_report_rounding_cannot_hide_resize_violation(self):
        policy, evidence = self.policy, self.evidence
        for kind in ("grow", "shrink"):
            with self.subTest(kind=kind):
                self.policy = copy.deepcopy(policy)
                self.evidence = copy.deepcopy(evidence)
                self.policy["metrics"][kind + "_duration_ms_max"] = .8
                self.evidence["measurement_pairs"][0]["treatment"][kind + "_durations_ms"][0] = .8000000001
                with self.assertRaisesRegex(ValueError, "threshold failed for " + kind):
                    self.evaluate()

    def test_success_ratio_checks_the_measured_fraction(self):
        # One failed SQL out of two billion still fails a policy requiring all successes.
        row = self.evidence["measurement_pairs"][0]["treatment"]
        row.update(sql_attempts=2_000_000_000, sql_successes=1_999_999_999)
        self.evidence["samples"].update(sql_success_ratio=2_000_000_024, sql_p99_ms=2_000_000_024)
        with self.assertRaisesRegex(ValueError, "threshold failed for sql_success_ratio"):
            self.evaluate()

    def test_relative_limit_equality_is_accepted_and_output_is_json(self):
        self.policy["metrics"].update(sql_p99_ms_max=1.1, sql_p99_regression_ratio_max=.1,
                                      observer_cpu_overhead_ratio_max=.8)
        self.evidence["measurement_pairs"][0]["treatment"]["sql_p99_ms"] = 1.1
        self.evidence["metrics"].update(sql_p99_ms=1.1, sql_p99_regression_ratio=.1)
        report = self.evaluate()
        self.assertEqual(report["metrics"]["sql_p99_regression_ratio"]["measured"], .1)
        self.assertEqual(json.loads(json.dumps(report, allow_nan=False)), report)
        self.assertEqual(slo.slo_measurements.summarize(self.policy, self.evidence), report["measurements"])

    def test_report_rounding_cannot_hide_observer_cpu_violation(self):
        self.policy["metrics"]["observer_cpu_overhead_ratio_max"] = .8
        self.evidence["measurement_pairs"][0]["baseline"]["sql_cpu_micros"] = 1_440_000.0001
        with self.assertRaisesRegex(ValueError, "threshold failed for observer_cpu_overhead_ratio"):
            self.evaluate()

    def test_subnormal_cpu_cannot_zero_the_comparison_denominator(self):
        self.evidence["measurement_pairs"][0]["observer_off"]["sql_cpu_micros"] = 5e-324
        with self.assertRaises(ValueError):
            self.evaluate()

    def test_report_does_not_replace_accepted_raw_measurement(self):
        self.evidence["metrics"]["sql_p99_ms"] = .7999999999
        report = self.evaluate()
        self.assertEqual(report["metrics"]["sql_p99_ms"]["measured"], .8)

    def test_regression_alone_cannot_pass_on_the_rounded_summary(self):
        self.policy["metrics"].update(sql_p99_ms_max=2, sql_p99_regression_ratio_max=.1)
        self.evidence["measurement_pairs"][0]["treatment"]["sql_p99_ms"] = 1.1000000001
        self.evidence["metrics"].update(sql_p99_ms=1.1000000001, sql_p99_regression_ratio=.1)
        with self.assertRaisesRegex(ValueError, "threshold failed for sql_p99_regression_ratio"):
            self.evaluate()

    def test_input_files_cannot_round_over_the_policy_boundary(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            manifest = root / "distribution.json"
            manifest.write_text(json.dumps({"version": VERSION}))
            self.evidence["distribution_manifest_sha256"] = hashlib.sha256(manifest.read_bytes()).hexdigest()
            self.policy["metrics"]["sql_p99_ms_max"] = .8
            policy, evidence = root / "policy.json", root / "evidence.json"
            valid_policy = json.dumps(self.policy)
            valid_evidence = json.dumps(self.evidence)
            policy.write_text(valid_policy)
            evidence.write_text(valid_evidence)
            self.assertTrue(slo.verify(policy, evidence, manifest)["slo_passed"])
            # Put the longer decimal in an actual treatment window, not in the reported summary.
            pairs = self.evidence["measurement_pairs"]
            pairs[0]["treatment"]["sql_p99_ms"] = "boundary"
            evidence.write_text(json.dumps(self.evidence).replace('"boundary"', '0.80000000000000001'))
            with self.assertRaisesRegex(ValueError, "precision"):
                slo.verify(policy, evidence, manifest)
            evidence.write_text(valid_evidence)
            policy.write_text(valid_policy.replace('"sql_p99_ms_max": 0.8', '"sql_p99_ms_max": 0.79999999999999999'))
            with self.assertRaisesRegex(ValueError, "precision"):
                slo.verify(policy, evidence, manifest)

    def test_decimal_round_trip_and_range(self):
        self.assertEqual(slo._json(b'{"x": 8.00e-1}', measurement=True), {"x": .8})
        for value in (b"1e-500", b"1e500", b"9007199254740991.9"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                slo._json(value, measurement=True)

    def _place_other_boot(self, index, offset_us):
        pairs = self.evidence["measurement_pairs"]
        instance = pairs[0]["baseline"]["instance"]
        for lane in ("observer_off", "baseline", "treatment"):
            window = pairs[index][lane]
            window["instance"].update(vm_uid=instance["vm_uid"], compute_instance_id=instance["compute_instance_id"])
            window["started_at_unix_micros"] += offset_us
            window["finished_at_unix_micros"] += offset_us

    def test_boot_label_change_cannot_duplicate_sql_windows(self):
        original = copy.deepcopy(self.evidence)
        # Same major and cross-major reuse, including one microsecond of overlap.
        for index in (1, 2):
            for offset in (0, 179_999_999):
                with self.subTest(index=index, offset=offset):
                    self.evidence = copy.deepcopy(original)
                    self._place_other_boot(index, offset)
                    with self.assertRaisesRegex(ValueError, "boot spans overlap"):
                        self.evaluate()

    def test_another_boot_cannot_fit_between_windows(self):
        # All six windows are disjoint, but boot A cannot resume after boot B.
        self._place_other_boot(1, 60_000_000)
        first = self.evidence["measurement_pairs"][0]
        for lane in ("baseline", "treatment"):
            first[lane]["started_at_unix_micros"] += 180_000_000
            first[lane]["finished_at_unix_micros"] += 180_000_000
        with self.assertRaisesRegex(ValueError, "boot spans overlap"):
            self.evaluate()

    def test_adjacent_boot_spans_allow_unordered_inputs(self):
        self._place_other_boot(1, 180_000_000)
        self.evidence["measurement_pairs"].reverse()
        report = self.evaluate()
        self.assertEqual(report["measurements"]["independent_boots"], {"17": 2, "18": 2})
        self.assertEqual(report["metrics"]["sql_success_ratio"]["samples"], 32)
