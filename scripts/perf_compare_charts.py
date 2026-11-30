#!/usr/bin/env python3
"""Charts for docs/perf/2026-11-quaxar-vs-rippled.md.

  perf_compare_charts.py OUT_DIR RIPPLED.jsonl QUAXAR.jsonl \
      RIPPLED_RESOURCES.csv QUAXAR_RESOURCES.csv [QUAXAR_RSS_GIB]

Latency ratios are rippled / quaxar over the request types both runs share,
leaving out the open-ledger-dependent ones (as rpc_latency_report.py does).
Resource figures come from resource_sampler.sh CSVs. QUAXAR_RSS_GIB replaces
quaxar's sampled RSS mean, for a reading taken at a longer uptime than the
sample. Needs matplotlib.
Also prints the numbers behind each chart.
"""
import csv
import math
import os
import statistics
import sys
from datetime import datetime

sys.path.insert(0, os.path.dirname(__file__))
import rpc_latency_report as report  # noqa: E402

import matplotlib  # noqa: E402

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402
import matplotlib.ticker  # noqa: E402

RIPPLED_C, QUAXAR_C, GRID_C, TEXT_C = "#9aa3ad", "#2563eb", "#e5e7eb", "#111827"
TIER_NAMES = {"trivial": "Trivial", "meta": "Server metadata", "admin": "Admin reads",
              "point": "Point lookups", "variant": "Variants", "medium": "Medium",
              "page": "Second pages", "dex": "DEX and AMM", "heavy": "Heavy", "error": "Error paths"}

plt.rcParams.update({
    "font.family": "sans-serif", "font.size": 10, "axes.edgecolor": GRID_C,
    "axes.labelcolor": TEXT_C, "xtick.color": TEXT_C, "ytick.color": TEXT_C,
    "axes.spines.top": False, "axes.spines.right": False, "svg.fonttype": "none",
})


def excluded(case):
    return case in ("book_changes", "ledger_header_method") or case.startswith("dex_simulate")


def geomean(values):
    return math.exp(statistics.fmean(math.log(v) for v in values))


def latency(rippled_path, quaxar_path):
    samples, _, _ = report.load([rippled_path, quaxar_path])
    stats = report.summarize(samples)
    servers = {key[0] for key in stats}
    rip = next(s for s in servers if s.startswith("rippled"))
    qua = next(s for s in servers if s.startswith("quaxar"))
    cases = [c for c in report.cases_in_order(stats)
             if (rip, c) in stats and (qua, c) in stats and not excluded(c)]
    return {c: (stats[(rip, c)], stats[(qua, c)]) for c in cases}


def finish(fig, out_dir, name):
    fig.tight_layout()
    fig.savefig(os.path.join(out_dir, name), format="svg", bbox_inches="tight")
    if os.environ.get("CHART_PNG"):
        fig.savefig(os.path.join(out_dir, name[:-4] + ".png"), dpi=110, bbox_inches="tight")
    plt.close(fig)


def label_bars(ax, bars, fmt, inside=False):
    for bar in bars:
        value = bar.get_height()
        ax.annotate(fmt(value), (bar.get_x() + bar.get_width() / 2, value),
                    xytext=(0, 3), textcoords="offset points", ha="center", va="bottom",
                    fontsize=9, color=TEXT_C)


def chart_headline(pairs, out_dir):
    pcts = ["p50", "p90", "p99"]
    gms = [geomean([r[p] / q[p] for r, q in pairs.values()]) for p in pcts]
    meds = [statistics.median([r[p] / q[p] for r, q in pairs.values()]) for p in pcts]
    print("headline geomean", [round(v, 2) for v in gms], "median", [round(v, 2) for v in meds])
    fig, ax = plt.subplots(figsize=(6.4, 3.4))
    x = range(len(pcts))
    width = 0.36
    b1 = ax.bar([i - width / 2 for i in x], gms, width, color=QUAXAR_C, label="geometric mean")
    b2 = ax.bar([i + width / 2 for i in x], meds, width, color="#93c5fd", label="median")
    label_bars(ax, b1, lambda v: f"{v:.2f}x")
    label_bars(ax, b2, lambda v: f"{v:.2f}x")
    ax.axhline(1, color=TEXT_C, linewidth=0.8, linestyle="--")
    ax.set_xticks(list(x), pcts)
    ax.set_ylabel("speedup (rippled ÷ quaxar)")
    ax.set_ylim(0, max(gms) * 1.25)
    ax.set_title(f"quaxar speedup over rippled, {len(pairs)} request types", loc="left", fontsize=11)
    ax.legend(frameon=False, loc="upper left")
    ax.yaxis.grid(True, color=GRID_C)
    ax.set_axisbelow(True)
    finish(fig, out_dir, "fig1-speedup.svg")


def chart_tiers(pairs, out_dir):
    tiers = {}
    for case, (r, q) in pairs.items():
        tiers.setdefault(q["tier"], []).append((r, q))
    order = [t for t in report.TIER_ORDER if t in tiers]
    rip = [statistics.median(r["p50"] for r, _ in tiers[t]) for t in order]
    qua = [statistics.median(q["p50"] for _, q in tiers[t]) for t in order]
    ratio = [geomean([r["p50"] / q["p50"] for r, q in tiers[t]]) for t in order]
    for t, a, b, c in zip(order, rip, qua, ratio):
        print(f"tier {t}: n={len(tiers[t])} rippled {a:.3f} quaxar {b:.3f} ratio {c:.2f}")
    fig, ax = plt.subplots(figsize=(7.2, 4.6))
    y = list(range(len(order)))[::-1]
    h = 0.38
    ax.barh([i + h / 2 for i in y], rip, h, color=RIPPLED_C, label="rippled 3.4.1")
    ax.barh([i - h / 2 for i in y], qua, h, color=QUAXAR_C, label="quaxar")
    ax.set_xscale("log")
    ticks = [0.2, 0.5, 1, 2, 5, 10, 20, 50]
    ax.set_xticks(ticks, [f"{t:g}" for t in ticks])
    ax.xaxis.set_minor_locator(matplotlib.ticker.NullLocator())
    ax.set_yticks(y, [f"{TIER_NAMES[t]} ({len(tiers[t])})" for t in order])
    for i, a, c in zip(y, rip, ratio):
        ax.annotate(f"{c:.2f}x", (a, i), xytext=(6, -3), textcoords="offset points",
                    fontsize=9, color=TEXT_C, fontweight="bold")
    ax.set_xlabel("median p50 latency, ms (log scale)")
    ax.set_xlim(0.2, max(rip) * 3)
    ax.set_title("p50 latency by request tier (labels: speedup)", loc="left", fontsize=11)
    ax.legend(frameon=False, loc="lower right")
    ax.xaxis.grid(True, color=GRID_C, which="major")
    ax.set_axisbelow(True)
    finish(fig, out_dir, "fig2-tiers.svg")


def chart_per_type(pairs, out_dir):
    for pct, name in (("p50", "fig3-per-type-p50.svg"), ("p90", "fig4-per-type-p90.svg")):
        ratios = sorted(r[pct] / q[pct] for r, q in pairs.values())
        print(f"per-type {pct}: min {ratios[0]:.2f} max {ratios[-1]:.2f} below 1: {sum(v < 1 for v in ratios)}")
        fig, ax = plt.subplots(figsize=(7.2, 3.0))
        ax.bar(range(len(ratios)), ratios, width=0.85,
               color=[QUAXAR_C if v >= 1 else "#dc2626" for v in ratios])
        ax.axhline(1, color=TEXT_C, linewidth=0.8, linestyle="--")
        ax.set_xlim(-1, len(ratios))
        ax.set_xticks([])
        ax.set_xlabel(f"{len(ratios)} request types, sorted")
        ax.set_ylabel(f"{pct} speedup")
        ax.set_title(f"{pct} speedup per request type (dashed line: equal)", loc="left", fontsize=11)
        ax.yaxis.grid(True, color=GRID_C)
        ax.set_axisbelow(True)
        finish(fig, out_dir, name)


def load_resources(path):
    rows = list(csv.DictReader(open(path)))
    for row in rows:
        row["ts"] = datetime.strptime(row["utc"], "%Y-%m-%dT%H:%M:%SZ").timestamp()
    span = rows[-1]["ts"] - rows[0]["ts"]

    def rate(key):
        return (int(rows[-1][key]) - int(rows[0][key])) / span

    store = [int(r["store_bytes"]) / 1e9 for r in rows]
    return {
        "hours": span / 3600, "rows": rows,
        "rss_gib": statistics.fmean(int(r["rss_kb"]) * 1024 / 2**30 for r in rows),
        "cpu": rate("cpu_ticks") / 100,
        "write_gbh": rate("write_bytes") * 3600 / 1e9,
        "read_mibs": rate("read_bytes") / 2**20,
        "store_median": statistics.median(store), "store_max": max(store),
        "psi": statistics.fmean(float(r["io_psi_some_avg10"]) for r in rows),
    }


def chart_resources(rip, qua, out_dir):
    panels = [
        ("Memory (RSS)", "GiB", rip["rss_gib"], qua["rss_gib"], "{:.1f}"),
        ("CPU", "cores", rip["cpu"], qua["cpu"], "{:.2f}"),
        ("Disk writes", "GB/h", rip["write_gbh"], qua["write_gbh"], "{:.0f}"),
        ("Disk reads", "MiB/s", rip["read_mibs"], qua["read_mibs"], "{:.1f}"),
        ("Store, median", "GB", rip["store_median"], qua["store_median"], "{:.1f}"),
        ("Store, peak", "GB", rip["store_max"], qua["store_max"], "{:.1f}"),
    ]
    for title, unit, a, b, fmt in panels:
        print(f"resource {title}: rippled {fmt.format(a)} quaxar {fmt.format(b)} {unit}")
    fig, axes = plt.subplots(1, len(panels), figsize=(10.5, 2.9))
    for ax, (title, unit, a, b, fmt) in zip(axes, panels):
        bars = ax.bar([0, 1], [a, b], color=[RIPPLED_C, QUAXAR_C], width=0.7)
        label_bars(ax, bars, lambda v, f=fmt: f.format(v))
        ax.set_xticks([0, 1], ["rippled", "quaxar"])
        ax.set_title(f"{title}\n{unit}", fontsize=10)
        ax.set_ylim(0, max(a, b) * 1.25)
        ax.set_yticks([])
        ax.spines["left"].set_visible(False)
    fig.suptitle("Resource use (lower is better)", x=0.01, ha="left", fontsize=11)
    finish(fig, out_dir, "fig5-resources.svg")


def chart_store(rip, qua, out_dir):
    fig, ax = plt.subplots(figsize=(7.2, 3.0))
    for res, color, name in ((rip, RIPPLED_C, "rippled (NuDB, rotation every ~34 min)"),
                             (qua, QUAXAR_C, "quaxar (fjall, continuous deletes)")):
        t0 = res["rows"][0]["ts"]
        ax.plot([(r["ts"] - t0) / 3600 for r in res["rows"]],
                [int(r["store_bytes"]) / 1e9 for r in res["rows"]], color=color, linewidth=1.6, label=name)
    ax.set_xlabel("hours from start of sampling")
    ax.set_ylabel("store on disk, GB")
    ax.set_ylim(0, 16.5)
    ax.set_title("Node store size over time (du -sb, every 30 s)", loc="left", fontsize=11)
    ax.legend(frameon=False, loc="upper right", fontsize=9)
    ax.yaxis.grid(True, color=GRID_C)
    ax.set_axisbelow(True)
    finish(fig, out_dir, "fig6-store-over-time.svg")


def main():
    out_dir, rippled_jsonl, quaxar_jsonl, rippled_csv, quaxar_csv = sys.argv[1:6]
    os.makedirs(out_dir, exist_ok=True)
    pairs = latency(rippled_jsonl, quaxar_jsonl)
    chart_headline(pairs, out_dir)
    chart_tiers(pairs, out_dir)
    chart_per_type(pairs, out_dir)
    rip, qua = load_resources(rippled_csv), load_resources(quaxar_csv)
    if len(sys.argv) > 6:
        qua["rss_gib"] = float(sys.argv[6])
    print(f"rippled sample {rip['hours']:.2f} h, quaxar sample {qua['hours']:.2f} h")
    chart_resources(rip, qua, out_dir)
    chart_store(rip, qua, out_dir)


if __name__ == "__main__":
    main()
