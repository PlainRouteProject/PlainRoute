"""Summarize proxy trials, requiring complete responses and matching origin counts."""
import argparse
import json
from pathlib import Path
from statistics import median


def collect(directory):
    trials = []
    for path in sorted(directory.glob("*.jsonl")):
        for line in path.read_text(encoding="utf-8").splitlines():
            sample = json.loads(line)
            if sample["Kind"] != "http":
                raise ValueError(f"{path}: only proxy runs can count toward the goal")
            if sample["Errors"] or sample["OK"] <= 0 or sample["BackRequests"] != sample["OK"]:
                raise ValueError(f"{path}: errors or unmatched backend count")
            if sample["Elapsed"] < sample["Seconds"]:
                raise ValueError(f"{path}: truncated run")
            trials.append(sample)
    if not trials or len({(t["Concurrency"], t["Seconds"]) for t in trials}) != 1:
        raise ValueError("use a single proxy.sh results directory with matching trials")
    return trials


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--require-goal", action="store_true")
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
        "median_p99_ms": median(t["P99ms"] for t in trials),
        "median_proxy_cores": median(t["ProxyCPU"] for t in trials) / 100,
        "max_sampled_rss_mib": max(t["ProxyRSSMiB"] for t in trials),
        "new_origin_connections": sum(t["BackConnects"] for t in trials),
        "goal_met": goal,
    }, indent=2))
    if args.require_goal and not goal:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
