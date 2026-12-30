"""Validate a complete Plainroute soak from the append-only sample log."""
import argparse
import json
import math
from pathlib import Path

DAY = 86400
LIMITS = {"rss_kib": (256 * 1024, 64 * 1024), "fds": (256, 32)}
COUNTERS = ("requests", "errors", "reloads", "rejected", "rss_peak_kib")


def reload_interval(duration):
    return max(3, min(300, duration // 4))


def samples(report):
    with (report / "samples.jsonl").open(encoding="utf-8") as source:
        for index, line in enumerate(source, 1):
            try:
                row = json.loads(line)
            except ValueError as exc:
                raise ValueError(f"line {index}: damaged sample") from exc
            if not isinstance(row, dict):
                raise ValueError(f"line {index}: expected an object")
            yield row


def verify(rows, duration):
    """Check all rows, including the last live process sample before shutdown."""
    if duration < 10:
        raise ValueError("duration must be at least 10 seconds")
    previous = baseline = None
    peak = {key: 0 for key in LIMITS}
    count = 0
    interval = reload_interval(duration)
    for count, row in enumerate(rows, 1):
        state = row.get("state")
        if previous and previous["state"] == "passed":
            raise ValueError("unexpected data after the terminal record")
        if state not in ("running", "passed"):
            raise ValueError(f"sample {count}: {state} {row.get('failure', '')}")
        if type(row.get("duration")) is not int or row["duration"] != duration:
            raise ValueError(f"sample {count}: expected a {duration}s run")
        seconds = row.get("seconds")
        if (type(seconds) not in (int, float) or not math.isfinite(seconds)
                or seconds < 0):
            raise ValueError(f"sample {count}: invalid elapsed time")
        for key in (*COUNTERS, *LIMITS):
            if type(row.get(key)) is not int or row[key] < 0:
                raise ValueError(f"sample {count}: invalid {key}")
        if row["errors"] or "failure" in row or "last_error" in row:
            raise ValueError(f"sample {count}: traffic or runner error")
        if row["reloads"] != row["rejected"]:
            raise ValueError(f"sample {count}: unpaired reloads")
        if previous is None:
            if state != "running" or seconds > 5 or row["reloads"]:
                raise ValueError("missing initial live sample")
        else:
            elapsed = seconds - previous["seconds"]
            if not 0 <= elapsed <= 75:
                raise ValueError(f"sample {count}: invalid sampling gap")
            if any(row[k] < previous[k] for k in COUNTERS):
                raise ValueError(f"sample {count}: counter decreased")
            if row["requests"] - previous["requests"] < int(elapsed):
                raise ValueError(f"sample {count}: traffic stalled")
            if row["reloads"] - previous["reloads"] > 1:
                raise ValueError(f"sample {count}: missing reload evidence")
            if state == "passed":
                if (type(row.get("exit_code")) is not int or row["exit_code"] != 0
                        or type(row.get("log_records")) is not int or row["log_records"] < 1):
                    raise ValueError("missing clean shutdown or access log evidence")
                if previous["seconds"] < duration or elapsed:
                    raise ValueError("live measurement did not cover requested duration")
                if any(row[k] != previous[k] for k in (*COUNTERS, *LIMITS)):
                    raise ValueError("terminal record differs from last live sample")
        if baseline is None and seconds >= min(60, duration / 2):
            baseline = row
        for key, (limit, growth) in LIMITS.items():
            value = row[key]
            if not 0 < value <= limit:
                raise ValueError(f"sample {count}: {key} outside 1..{limit}")
            if baseline and value - baseline[key] > growth:
                raise ValueError(f"sample {count}: {key} grew by more than {growth}")
            peak[key] = max(peak[key], value)
        if row["rss_peak_kib"] != peak["rss_kib"]:
            raise ValueError(f"sample {count}: inconsistent RSS peak")
        previous = row
    if not previous or previous["state"] != "passed":
        raise ValueError("incomplete run: no final passed record")
    if previous["requests"] < duration:
        raise ValueError("insufficient traffic")
    if previous["reloads"] < max(1, (duration - 1) // interval):
        raise ValueError("too few reload cycles")
    return dict(previous, samples=count, fds_peak=peak["fds"],
                baseline_rss_kib=baseline["rss_kib"], baseline_fds=baseline["fds"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path, help="directory containing samples.jsonl")
    parser.add_argument("--duration", type=int, default=DAY, help="expected seconds (default 86400)")
    args = parser.parse_args()
    try:
        summary = verify(samples(args.report), args.duration)
    except (OSError, ValueError, OverflowError) as exc:
        print(json.dumps({"state": "unverified", "reason": str(exc)}))
        raise SystemExit(1)
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
