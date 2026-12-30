"""Summarize proxy trials, requiring complete responses and matching origin counts."""
import argparse
import json
from pathlib import Path
from statistics import median


def collect(directory):
    trials = []
    paths = [directory] if directory.is_file() else sorted(directory.glob("*.jsonl"))
    for path in paths:
        if path.stat().st_size == 0:
            raise ValueError(f"{path}: missing result")
        for line in path.read_text(encoding="utf-8").splitlines():
            sample = json.loads(line)
            if sample["Kind"] != "http":
                raise ValueError(f"{path}: only proxy runs can count toward the goal")
            if sample["Errors"] or sample["OK"] <= 0 or sample["BackRequests"] != sample["OK"]:
                raise ValueError(f"{path}: errors or unmatched backend count")
            if not sample["Elapsed"] >= sample["Seconds"] > 0:
                raise ValueError(f"{path}: truncated run")
            trials.append(sample)
    if not trials or len({(t["Concurrency"], t["Seconds"]) for t in trials}) != 1:
        raise ValueError("use a single proxy.sh results directory with matching trials")
    return trials


def sustained(trials):
    """Require independent 30s+ runs and a full set of five-second windows."""
    return (
        len(trials) >= 3
        and len({t["Label"] for t in trials}) == len(trials)
        and all(
            t["Concurrency"] == 256 and t["Seconds"] >= 30 and t["Seconds"] % 5 == 0
            and t["OK"] / t["Elapsed"] >= 100_000
            and len(t.get("FiveSecondOK", [])) == t["Seconds"] // 5
            and min(t["FiveSecondOK"]) >= 500_000
            and sum(t["FiveSecondOK"]) <= t["OK"]
            for t in trials
        )
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--require-goal", action="store_true")
    parser.add_argument("--require-sustained", action="store_true")
    args = parser.parse_args()
    trials = collect(args.directory)
    rates = [row["OK"] / row["Elapsed"] for row in trials]
    goal = len(trials) >= 3 and trials[0]["Seconds"] >= 30 and median(rates) >= 100_000
    print(json.dumps({
        "trials": len(trials),
        "clients": trials[0]["Concurrency"],
        "seconds_per_trial": trials[0]["Seconds"],
        "successes": sum(t["OK"] for t in trials),
        "median_rps": median(rates),
        "best_rps": max(rates),
        "worst_rps": min(rates),
        "min_five_second_rps": min((n/5 for t in trials for n in t.get("FiveSecondOK", [])), default=None),
        "sustained": sustained(trials),
        "median_p99_ms": median(t["P99ms"] for t in trials),
        "median_proxy_cores": median(t["ProxyCPU"] for t in trials) / 100,
        "max_sampled_rss_mib": max(t["ProxyRSSMiB"] for t in trials),
        "new_origin_connections": sum(t["BackConnects"] for t in trials),
        "goal_met": goal,
    }, indent=2))
    if (args.require_goal and not goal) or (args.require_sustained and not sustained(trials)):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
