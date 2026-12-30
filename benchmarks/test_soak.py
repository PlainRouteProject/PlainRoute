"""Synthetic evidence for the soak gate. No Docker or network required."""
import json
import tempfile
import unittest
from pathlib import Path

from verify_soak import DAY, reload_interval, samples, verify


def complete(duration=60):
    rows = []
    step = min(60, reload_interval(duration))
    for seconds in [*range(0, duration, step), duration]:
        cycles = min(seconds, duration - 1) // reload_interval(duration)
        rows.append(dict(state="running", seconds=seconds, duration=duration,
                         requests=10 * seconds, errors=0, reloads=cycles, rejected=cycles,
                         fds=21, rss_kib=8192, rss_peak_kib=8192))
    rows.append(dict(rows[-1], state="passed", exit_code=0, log_records=25))
    return rows


class TestEvidence(unittest.TestCase):
    def test_complete(self):
        for seconds in (10, 15, 60, 90, DAY):
            rows = complete(seconds)
            summary = verify(rows, seconds)
            self.assertEqual(summary["state"], "passed")
            self.assertEqual(summary["fds_peak"], 21)
            self.assertEqual(summary["samples"], len(rows))

    def test_interrupted_or_incomplete_cannot_pass(self):
        rows = complete()
        for case in ([], rows[:-1], [rows[-1]], rows + rows,
                     rows[:-2] + [dict(rows[-1], seconds=45)],
                     rows[:-1] + [dict(rows[-1], state="interrupted")],
                     rows[:-1] + [dict(rows[-1], state="failed")],
                     rows[:-1] + [dict(rows[-1], exit_code=1)],
                     rows[:-1] + [dict(rows[-1], log_records=0)]):
            with self.assertRaises(ValueError):
                verify(case, 60)
        with self.assertRaisesRegex(ValueError, "86400"):
            verify(rows, DAY)

    def test_rejects_bad_samples_before_pass(self):
        for patch in (dict(errors=1), dict(requests=0), dict(seconds=float("nan")),
                      dict(rejected=0), dict(fds=0), dict(fds=257),
                      dict(rss_kib=300000, rss_peak_kib=300000),
                      dict(fds=True), dict(rss_peak_kib=8200)):
            rows = complete()
            rows[1].update(patch)
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                verify(rows, 60)

    def test_growth_gaps_and_missing_cycles(self):
        for patch in (dict(fds=60), dict(rss_kib=100000, rss_peak_kib=100000)):
            rows = complete()
            rows[3].update(patch)
            with self.assertRaisesRegex(ValueError, "grew"):
                verify(rows, 60)
        rows = complete(DAY)
        del rows[100]
        with self.assertRaisesRegex(ValueError, "gap"):
            verify(rows, DAY)
        rows = [dict(row, reloads=0, rejected=0) for row in complete()]
        with self.assertRaisesRegex(ValueError, "too few"):
            verify(rows, 60)

    def test_truncated_file(self):
        with tempfile.TemporaryDirectory() as folder:
            report = Path(folder)
            path = report / "samples.jsonl"
            lines = [json.dumps(row) for row in complete()]
            path.write_text("\n".join(lines), encoding="utf-8")
            self.assertEqual(verify(samples(report), 60)["requests"], 600)
            path.write_text("\n".join(lines)[:-3], encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "damaged"):
                verify(samples(report), 60)
