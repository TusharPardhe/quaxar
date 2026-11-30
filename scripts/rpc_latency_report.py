#!/usr/bin/env python3
"""Summarize rpc_latency_bench.py samples into Markdown tables and charts.

"first call" is call 0 of each round. It follows the health check with no
pause, so it measures a busy connection; later calls follow a pause.

  rpc_latency_report.py OUT_DIR samples1.jsonl [samples2.jsonl ...]

Groups samples by (server label, case). For each it reports n, p50, p90, p95,
mean, standard deviation, min, max, the first request of each round
and the spread of per-round medians. p99 is reported only with at least 100
samples. Charts need matplotlib; without it only the tables are written.
"""
import collections
import json
import math
import os
import statistics
import sys

TIER_ORDER = {"trivial": 0, "meta": 1, "admin": 2, "point": 3, "variant": 4, "medium": 5, "page": 6,
              "dex": 7, "heavy": 8, "error": 9}


def pct(values, q):
    """Nearest-rank percentile, q in (0, 100]."""
    ordered = sorted(values)
    rank = max(1, math.ceil(q / 100 * len(ordered)))
    return ordered[rank - 1]


def load(paths):
    samples, metas, aborts = [], [], []
    for path in paths:
        for line in open(path):
            row = json.loads(line)
            if row["kind"] == "sample":
                samples.append(row)
            elif row["kind"] == "meta":
                metas.append(row)
            elif row["kind"] == "abort":
                aborts.append(row)
    return samples, metas, aborts


def who(row):
    return row["server"] + (f" ({row['label']})" if row.get("label") else "")


def summarize(samples):
    groups = collections.defaultdict(list)
    for row in samples:
        groups[(who(row), row["case"])].append(row)
    stats = {}
    for key, rows in groups.items():
        good = [r["lat_us"] / 1000 for r in rows if r["ok"] and r["lat_us"] is not None]
        warm = [r["lat_us"] / 1000 for r in rows if r["ok"] and r["i"] > 0]
        cold = [r["lat_us"] / 1000 for r in rows if r["ok"] and r["i"] == 0]
        rounds = collections.defaultdict(list)
        for r in rows:
            if r["ok"]:
                rounds[r["round"]].append(r["lat_us"] / 1000)
        round_p50 = [statistics.median(v) for _, v in sorted(rounds.items())]
        stats[key] = {
            "tier": rows[0]["tier"], "method": rows[0]["method"], "n": len(good),
            "errors": sum(1 for r in rows if not r["ok"]),
            "p50": pct(good, 50) if good else None, "p90": pct(good, 90) if good else None,
            "p95": pct(good, 95) if good else None,
            "p99": pct(good, 99) if len(good) >= 100 else None,
            "mean": statistics.fmean(good) if good else None,
            "stdev": statistics.stdev(good) if len(good) > 1 else 0.0,
            "min": min(good) if good else None, "max": max(good) if good else None,
            "warm_p50": pct(warm, 50) if warm else None,
            "cold_p50": statistics.median(cold) if cold else None,
            "round_p50": round_p50,
            "bytes": statistics.median([r["bytes"] for r in rows]) if rows else 0,
            "digests": sorted({r["digest"] for r in rows if r.get("digest")}),
            "engine": ",".join(sorted({r["engine"] for r in rows if r.get("engine")})),
        }
    return stats


def ms(value):
    if value is None:
        return "-"
    return f"{value:.3f}" if value < 1 else f"{value:.2f}" if value < 100 else f"{value:.0f}"


def cases_in_order(stats):
    tiers = {}
    for (_, case), s in stats.items():
        tiers[case] = s["tier"]
    return sorted(tiers, key=lambda c: (TIER_ORDER.get(tiers[c], 9), c))


def write_tables(stats, servers, handle):
    for server in servers:
        handle.write(f"\n### {server}\n\nTimes in ms.\n\n")
        handle.write("| case | tier | n | p50 | p90 | p95 | p99 | mean | sd | min | max | first-call p50 | round p50 range | KB | errors | tx result |\n")
        handle.write("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n")
        for case in cases_in_order(stats):
            s = stats.get((server, case))
            if not s:
                continue
            spread = f"{ms(min(s['round_p50']))}–{ms(max(s['round_p50']))}" if s["round_p50"] else "-"
            handle.write(f"| {case} | {s['tier']} | {s['n']} | {ms(s['p50'])} | {ms(s['p90'])} | {ms(s['p95'])} | "
                         f"{ms(s['p99'])} | {ms(s['mean'])} | {ms(s['stdev'])} | {ms(s['min'])} | {ms(s['max'])} | "
                         f"{ms(s['cold_p50'])} | {spread} | {s['bytes'] / 1024:.1f} | {s['errors']} | {s.get('engine') or ''} |\n")


def write_comparison(stats, servers, handle):
    if len(servers) < 2:
        return
    base, other = servers[0], servers[1]
    handle.write(f"\n### {other} vs {base}\n\nRatio = {base} p50 / {other} p50 (above 1 means {other} is faster).\n\n")
    handle.write(f"| case | {base} p50 | {other} p50 | ratio p50 | {base} p90 | {other} p90 | ratio p90 | same result |\n")
    handle.write("|---|---|---|---|---|---|---|---|\n")
    for case in cases_in_order(stats):
        a, b = stats.get((base, case)), stats.get((other, case))
        if not a or not b or not a["p50"] or not b["p50"]:
            continue
        same = "yes" if a["digests"] and a["digests"] == b["digests"] else "no" if a["digests"] and b["digests"] else "-"
        handle.write(f"| {case} | {ms(a['p50'])} | {ms(b['p50'])} | {a['p50'] / b['p50']:.2f}x | "
                     f"{ms(a['p90'])} | {ms(b['p90'])} | {a['p90'] / b['p90']:.2f}x | {same} |\n")


def charts(stats, servers, samples, out_dir):
    try:
        import matplotlib
        matplotlib.use("Agg")
        import matplotlib.pyplot as plt
    except ImportError:
        return []
    files = []
    cases = cases_in_order(stats)
    width = 0.8 / max(1, len(servers))

    for metric in ("p50", "p90"):
        fig, ax = plt.subplots(figsize=(14, 6))
        for idx, server in enumerate(servers):
            values = [stats.get((server, c), {}).get(metric) or 0 for c in cases]
            ax.bar([x + idx * width for x in range(len(cases))], values, width, label=server)
        ax.set_yscale("log")
        ax.set_ylabel(f"{metric} latency (ms, log scale)")
        ax.set_xticks([x + width * (len(servers) - 1) / 2 for x in range(len(cases))])
        ax.set_xticklabels(cases, rotation=70, ha="right", fontsize=8)
        ax.set_title(f"{metric} latency per request type")
        ax.legend()
        ax.grid(axis="y", which="both", alpha=0.3)
        fig.tight_layout()
        name = f"latency_{metric}.png"
        fig.savefig(os.path.join(out_dir, name), dpi=130)
        plt.close(fig)
        files.append(name)

    for server in servers:
        fig, ax = plt.subplots(figsize=(14, 6))
        data = [[r["lat_us"] / 1000 for r in samples if who(r) == server and r["case"] == c and r["ok"]] for c in cases]
        ax.boxplot([d or [0] for d in data], whis=(5, 95), showfliers=True)
        ax.set_yscale("log")
        ax.set_xticks(range(1, len(cases) + 1))
        ax.set_xticklabels(cases, rotation=70, ha="right", fontsize=8)
        ax.set_ylabel("latency (ms, log scale)")
        ax.set_title(f"{server}: latency distribution (box: p25–p75, whiskers: p5–p95)")
        ax.grid(axis="y", which="both", alpha=0.3)
        fig.tight_layout()
        name = "distribution_" + "".join(ch if ch.isalnum() else "_" for ch in server).strip("_") + ".png"
        fig.savefig(os.path.join(out_dir, name), dpi=130)
        plt.close(fig)
        files.append(name)

    if len(servers) >= 2:
        base, other = servers[0], servers[1]
        ratio_cases = [c for c in cases if stats.get((base, c), {}).get("p50") and stats.get((other, c), {}).get("p50")]
        ratios = [stats[(base, c)]["p50"] / stats[(other, c)]["p50"] for c in ratio_cases]
        fig, ax = plt.subplots(figsize=(10, max(4, len(ratio_cases) * 0.3)))
        ax.barh(ratio_cases, ratios, color=["tab:green" if r >= 1 else "tab:red" for r in ratios])
        ax.axvline(1, color="black", linewidth=1)
        ax.set_xscale("log")
        ax.set_xlabel(f"{base} p50 / {other} p50 (log scale; right of 1 = {other} faster)")
        ax.invert_yaxis()
        fig.tight_layout()
        fig.savefig(os.path.join(out_dir, "ratio_p50.png"), dpi=130)
        plt.close(fig)
        files.append("ratio_p50.png")
    return files


def main():
    out_dir, paths = sys.argv[1], sys.argv[2:]
    os.makedirs(out_dir, exist_ok=True)
    samples, metas, aborts = load(paths)
    stats = summarize(samples)
    servers = []
    for row in samples:
        if who(row) not in servers:
            servers.append(who(row))
    files = charts(stats, servers, samples, out_dir)
    with open(os.path.join(out_dir, "summary.md"), "w") as handle:
        handle.write("# RPC latency results\n\n")
        for meta in metas:
            handle.write(f"- {meta['server']} {meta.get('label', '')}: build `{meta['build']}`, host `{meta['host']}`, "
                         f"pinned ledger {meta['pinned_ledger']}, {meta['rounds']} rounds × {meta['calls']} calls, "
                         f"pause {meta['pause_ms']} ms, started {meta['started']}\n")
        for abort in aborts:
            handle.write(f"- ABORTED in round {abort['round']} at {abort['case']}: {abort['why']}\n")
        write_comparison(stats, servers, handle)
        write_tables(stats, servers, handle)
        for name in files:
            handle.write(f"\n![{name}]({name})\n")
    json.dump({f"{k[0]}|{k[1]}": v for k, v in stats.items()}, open(os.path.join(out_dir, "stats.json"), "w"), indent=1)
    print(f"wrote {out_dir}/summary.md, stats.json and {len(files)} charts")


if __name__ == "__main__":
    main()
