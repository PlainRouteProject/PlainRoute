"""Check the release gate without running the network workload."""
import json
from pathlib import Path
import tempfile
import unittest

from summarize import collect, sustained


class SustainedTests(unittest.TestCase):
    def setUp(self):
        self.trials = [dict(Label=f"run{i}", Concurrency=256, Seconds=30, Elapsed=30,
                            OK=3_000_000, BackRequests=3_000_000, Kind="http", Errors=0,
                            FiveSecondOK=[500_000]*6) for i in range(3)]

    def test_exact_target_and_independent_runs(self):
        self.assertTrue(sustained(self.trials))
        self.assertFalse(sustained(self.trials[:2]))
        self.assertFalse(sustained(self.trials[:2]+self.trials[:1]))

    def test_dip_hidden_by_average(self):
        self.trials[1]["FiveSecondOK"][:2] = [499_999, 500_001]
        self.assertFalse(sustained(self.trials))

    def test_legacy_or_short_trial(self):
        self.trials[2].pop("FiveSecondOK")
        self.assertFalse(sustained(self.trials))
        self.trials[2].update(Seconds=10, FiveSecondOK=[500_000]*2)
        self.assertFalse(sustained(self.trials))

    def test_reject_incomplete_or_cached_trials(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d)/"row.jsonl"
            for change in (dict(Errors=1), dict(Elapsed=29), dict(BackRequests=1), dict(Kind="direct")):
                path.write_text(json.dumps(self.trials[0] | change), encoding="utf-8")
                with self.assertRaises(ValueError):
                    collect(path)
