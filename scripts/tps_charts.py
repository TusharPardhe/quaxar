#!/usr/bin/env python3
"""Charts for docs/perf/2026-11-28-throughput-vs-rippled.md.

  tps_charts.py RESULTS_DIR OUT_DIR

RESULTS_DIR is a tps run's results directory (e.g. ~/.quaxar-tools/tps/r5/results)
holding the run subdirectories named in RUNS. Writes SVG figures to OUT_DIR
and prints the numbers behind each one. Needs matplotlib.
"""
import calendar
import csv
import glob
import json
import os
import statistics as st
import sys

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402

RIPPLED_C, QUAXAR_C, TIMER_C, GRID_C, TEXT_C, LATE_C = (
    "#9aa3ad", "#2563eb", "#f59e0b", "#e5e7eb", "#111827", "#dc2626")
plt.rcParams.update({
    "font.family": "sans-serif", "font.size": 10, "axes.edgecolor": GRID_C,
    "axes.labelcolor": TEXT_C, "xtick.color": TEXT_C, "ytick.color": TEXT_C,
    "axes.spines.top": False, "axes.spines.right": False, "svg.fonttype": "none",
    "axes.grid": True, "grid.color": GRID_C, "grid.linewidth": 0.6,
})

RAMP = [100, 150, 200, 250, 300, 350, 400, 500, 600]
STRESS = [300, 400, 500, 600, 800, 1000, 1300]


def t(h, m, s):
    return calendar.timegm((2026, 11, 28, h, m, s))


# run: (start, [(rate, secs)])
RUNS = {
    "rampA": (t(10, 2, 2), [(r, 120) for r in RAMP]),
    "rampB": (t(10, 25, 50), [(r, 120) for r in RAMP]),
    "stressA": (t(13, 12, 15), [(r, 120) for r in STRESS]),
    "stressB2": (t(13, 43, 31), [(r, 120) for r in STRESS]),
    "holdA250": (t(14, 8, 25), [(250, 3000)]),
    "holdA300": (t(12, 1, 32), [(300, 3600)]),
    "holdB300": (t(10, 50, 4), [(300, 3600)]),
}


def ledgers(root, run):
    rows = [json.loads(x) for x in open(os.path.join(root, run, "ledgers.jsonl"))]
    return [r for r in rows if r.get("kind") == "ledger" and r.get("interval_s")]


def steps(root, run):
    """Per step: rate, landed TPS, ledgers, mean interval, late share."""
    start, spec = RUNS[run]
    L = ledgers(root, run)
    out, t0 = [], start
    for rate, secs in spec:
        x = [l for l in L if t0 + 15 <= l["unix"] < t0 + secs]
        if x:
            dt = x[-1]["unix"] - x[0]["unix"] + x[0]["interval_s"]
            iv = [l["interval_s"] for l in x]
            out.append(dict(rate=rate, landed=sum(l["txn_count"] for l in x) / dt, n=len(x),
                            mean=st.mean(iv), p90=sorted(iv)[int(0.9 * len(iv))],
                            late=100 * sum(v > 5 for v in iv) / len(iv)))
        else:
            out.append(dict(rate=rate, landed=0, n=0, mean=None, p90=None, late=None))
        t0 += secs
    return out


def finish(fig, out, name):
    fig.tight_layout()
    fig.savefig(os.path.join(out, name), format="svg", bbox_inches="tight")
    plt.close(fig)


def label(ax, bars, fmt):
    for b in bars:
        ax.annotate(fmt(b.get_height()), (b.get_x() + b.get_width() / 2, b.get_height()),
                    xytext=(0, 3), textcoords="offset points", ha="center", va="bottom",
                    fontsize=9, color=TEXT_C)


def fig_headline(out):
    names = ["rippled\n(RippleX 2025)", "quaxar", "quaxar peak\n(no deadline, 6.9 s ledgers)"]
    vals = [161.22, 250, 497]
    fig, ax = plt.subplots(figsize=(6.4, 3.4))
    bars = ax.bar(names, vals, color=[RIPPLED_C, QUAXAR_C, "#93c5fd"], width=0.55)
    bars[2].set_hatch("//")
    label(ax, bars, lambda v: f"{v:.0f} TPS")
    ax.set_ylabel("payments per second")
    ax.set_title("Payments per second on the RippleX 2025 layout", fontsize=11, color=TEXT_C)
    ax.annotate("1.55×", (1, 250), xytext=(0, 18), textcoords="offset points",
                ha="center", fontsize=11, color=QUAXAR_C, weight="bold")
    ax.plot([-0.3, 1.3], [375, 375], color="#9ca3af", linewidth=0.8)
    ax.text(0.5, 385, "sustained, ≤1% of ledgers late", ha="center", fontsize=8.5, color="#4b5563")
    ax.set_ylim(0, 620)
    ax.grid(axis="x", visible=False)
    finish(fig, out, "fig1-headline.svg")
    print("fig1", dict(zip(["rippled", "quaxar", "peak"], vals)))


def fig_landed(root, out):
    fig, ax = plt.subplots(figsize=(6.4, 3.6))
    for run, name, c in (("rampA", "quaxar", QUAXAR_C), ("rampB", "quaxar (rippled ticks)", TIMER_C)):
        s = steps(root, run)
        ax.plot([x["rate"] for x in s], [x["landed"] for x in s], "o-", color=c, label=name)
        print("fig2", run, [(x["rate"], round(x["landed"])) for x in s])
    for run, c in (("stressA", QUAXAR_C), ("stressB2", TIMER_C)):
        s = steps(root, run)
        ax.plot([x["rate"] for x in s], [x["landed"] for x in s], "s--", color=c, alpha=0.55,
                label=f"{'quaxar' if run == 'stressA' else 'rippled ticks'} stress run")
        print("fig2", run, [(x["rate"], round(x["landed"])) for x in s])
    ax.plot([0, 1300], [0, 1300], ":", color=TEXT_C, linewidth=0.8, label="landed = sent")
    ax.axvspan(0, 250, color="#dcfce7", zorder=0)
    ax.text(125, 1150, "within the\n5 s deadline", ha="center", fontsize=9, color="#166534")
    ax.set_xlabel("payments sent per second")
    ax.set_ylabel("payments landing in validated ledgers / s")
    ax.set_xlim(0, 1350)
    ax.set_ylim(0, 1350)
    ax.legend(fontsize=8, frameon=False, loc="upper right")
    ax.set_title("What actually lands as the load rises", fontsize=11, color=TEXT_C)
    finish(fig, out, "fig2-landed.svg")


def fig_interval(root, out):
    fig, ax = plt.subplots(figsize=(6.4, 3.6))
    for run, name, c in (("rampA", "quaxar", QUAXAR_C), ("rampB", "quaxar (rippled ticks)", TIMER_C)):
        s = [x for x in steps(root, run) if x["mean"]]
        ax.plot([x["rate"] for x in s], [x["mean"] for x in s], "o-", color=c, label=f"{name}, mean")
        ax.plot([x["rate"] for x in s], [x["p90"] for x in s], "o:", color=c, alpha=0.6, label=f"{name}, p90")
        print("fig3", run, [(x["rate"], round(x["mean"], 2), round(x["p90"], 2)) for x in s])
    ax.axhline(5, color=LATE_C, linewidth=1, linestyle="--")
    ax.text(110, 5.25, "5 s deadline", color=LATE_C, fontsize=9)
    ax.axhline(3.91, color=RIPPLED_C, linewidth=1, linestyle="-.")
    ax.text(600, 3.35, "rippled mean at 161 TPS: 3.91 s", ha="right", color="#4b5563", fontsize=8)
    ax.set_xlabel("payments sent per second")
    ax.set_ylabel("seconds between validated ledgers")
    ax.set_ylim(0, 14)
    ax.legend(fontsize=8, frameon=False, loc="upper left")
    ax.set_title("Ledger interval during the ramp", fontsize=11, color=TEXT_C)
    finish(fig, out, "fig3-interval.svg")


def fig_late(root, out):
    a, b = steps(root, "rampA"), steps(root, "rampB")
    rates = [x["rate"] for x in a]
    fig, ax = plt.subplots(figsize=(6.4, 3.2))
    w = 0.38
    xs = range(len(rates))
    b1 = ax.bar([i - w / 2 for i in xs], [x["late"] or 0 for x in a], w, color=QUAXAR_C, label="quaxar")
    b2 = ax.bar([i + w / 2 for i in xs], [x["late"] or 0 for x in b], w, color=TIMER_C, label="quaxar (rippled ticks)")
    for bars in (b1, b2):
        for bar in bars:
            if bar.get_height() > 0:
                ax.annotate(f"{bar.get_height():.0f}", (bar.get_x() + bar.get_width() / 2, bar.get_height()),
                            xytext=(0, 2), textcoords="offset points", ha="center", va="bottom", fontsize=7.5)
    ax.set_xticks(list(xs), [str(r) for r in rates])
    ax.set_xlabel("payments sent per second (120 s per step)")
    ax.set_ylabel("% of ledgers over 5 s")
    ax.set_ylim(0, 115)
    ax.grid(axis="x", visible=False)
    ax.legend(fontsize=8, frameon=False, loc="upper left")
    ax.set_title("Share of late ledgers per step", fontsize=11, color=TEXT_C)
    finish(fig, out, "fig4-late-share.svg")
    print("fig4", [(r, x["late"], y["late"]) for r, x, y in zip(rates, a, b)])


def fig_hold(root, out):
    fig, axes = plt.subplots(3, 1, figsize=(6.4, 6.2), sharey=True)
    for ax, (run, title, c) in zip(axes, (
            ("holdA250", "quaxar, 250 TPS for 50 min: 4 of 855 late (0.47%)", QUAXAR_C),
            ("holdA300", "quaxar, 300 TPS for 60 min: 47 of 866 late (5.4%)", QUAXAR_C),
            ("holdB300", "quaxar (rippled ticks), 300 TPS for 60 min: 45 of 839 late (5.4%)", TIMER_C))):
        start, spec = RUNS[run]
        x = [l for l in ledgers(root, run) if start + 15 <= l["unix"] < start + spec[0][1]]
        mins = [(l["unix"] - start) / 60 for l in x]
        iv = [l["interval_s"] for l in x]
        ax.scatter(mins, iv, s=4, color=[LATE_C if v > 5 else c for v in iv])
        ax.axhline(5, color=LATE_C, linewidth=0.8, linestyle="--")
        ax.set_title(title, fontsize=9.5, color=TEXT_C, loc="left")
        ax.set_ylim(0, 8)
        ax.set_ylabel("interval (s)")
        print("fig5", run, len(iv), sum(v > 5 for v in iv))
    axes[-1].set_xlabel("minutes into the run")
    finish(fig, out, "fig5-holds.svg")


def fig_sizes(root, out):
    names = {"holdA250": "hold 250\nquaxar", "holdA300": "hold 300\nquaxar",
             "holdB300": "hold 300\nrippled ticks", "rampA": "ramp\nquaxar",
             "rampB": "ramp\nrippled ticks", "stressA": "stress\nquaxar", "stressB2": "stress\nrippled ticks"}
    runs = list(names)
    within, anyl = [], []
    for run in runs:
        start, spec = RUNS[run]
        win, t0 = [], start
        for _, secs in spec:
            win.append((t0 + 15, t0 + secs))
            t0 += secs
        L = ledgers(root, run)
        inwin = {l["ledger_index"] for l in L if any(a <= l["unix"] < b for a, b in win)}
        # A ledger only counts as "within 5 s" if the one before it was too,
        # so a catch-up ledger after a late one is not credited.
        prev_ok = {L[i]["ledger_index"]: L[i - 1]["interval_s"] <= 5 for i in range(1, len(L))}
        ok = [l["txn_count"] for l in L if l["ledger_index"] in inwin
              and l["interval_s"] <= 5 and prev_ok.get(l["ledger_index"], False)]
        within.append(max(ok))
        anyl.append(max(l["txn_count"] for l in L if l["ledger_index"] in inwin))
    fig, ax = plt.subplots(figsize=(6.8, 3.6))
    w = 0.38
    xs = range(len(runs))
    b1 = ax.bar([i - w / 2 for i in xs], within, w, color=QUAXAR_C, label="largest validated within 5 s")
    b2 = ax.bar([i + w / 2 for i in xs], anyl, w, color="#93c5fd", hatch="//", label="largest overall (past 5 s)")
    label(ax, b1, lambda v: f"{v:,.0f}")
    label(ax, b2, lambda v: f"{v:,.0f}")
    ax.axhline(3254, color=RIPPLED_C, linestyle="-.", linewidth=1)
    ax.text(-0.45, 3500, "mainnet record: 3,254 (mostly XRP payments)", ha="left", fontsize=8, color="#4b5563")
    ax.set_xticks(list(xs), [names[r] for r in runs], fontsize=8)
    ax.set_ylabel("transactions in one ledger")
    ax.set_ylim(0, 14000)
    ax.grid(axis="x", visible=False)
    ax.legend(fontsize=8, frameon=False, loc="upper left", bbox_to_anchor=(0, 0.93))
    ax.set_title("Largest ledgers", fontsize=11, color=TEXT_C)
    finish(fig, out, "fig6-ledger-size.svg")
    print("fig6", list(zip(runs, within, anyl)))


def fig_accept(out):
    parts = [("build", 613, QUAXAR_C), ("persist", 128, "#60a5fa"), ("rebuild", 305, "#93c5fd")]
    fig, ax = plt.subplots(figsize=(6.4, 1.9))
    left = 0
    for name, ms, c in parts:
        ax.barh([0], [ms], left=left, color=c)
        ax.text(left + ms / 2, 0, f"{name}\n{ms} ms", ha="center", va="center", fontsize=9,
                color="white" if c == QUAXAR_C else TEXT_C)
        left += ms
    ax.axvline(1000, color=LATE_C, linestyle="--", linewidth=1)
    ax.text(1005, 0.32, "1 s", color=LATE_C, fontsize=9)
    ax.set_yticks([])
    ax.set_xlim(0, 1150)
    ax.set_xlabel("milliseconds per ledger at 300 TPS (median of each part; 1,236 payments)")
    ax.set_title("Where a validator spends its accept time", fontsize=11, color=TEXT_C)
    ax.grid(False)
    finish(fig, out, "fig7-accept.svg")


def fig_hosts(root, out):
    start, spec = RUNS["holdA250"]
    hosts = ["v0", "v1", "v2", "v3", "v4", "p0", "p1", "p2", "p3"]
    cores, rss = [], []
    for h in hosts:
        w = [r for r in csv.DictReader(open(os.path.join(root, "holdA250", f"sample-{h}.csv")))
             if start + 15 <= float(r["unix"]) < start + spec[0][1]]
        span = float(w[-1]["unix"]) - float(w[0]["unix"])
        cores.append((float(w[-1]["quaxar_cpu_ticks"]) - float(w[0]["quaxar_cpu_ticks"])) / 100 / span)
        rss.append(st.mean(float(r["quaxar_rss_kb"]) / 1048576 for r in w))
    fig, (a1, a2) = plt.subplots(1, 2, figsize=(7.2, 3.0))
    colors = [QUAXAR_C] * 5 + ["#60a5fa"] * 4
    label(a1, a1.bar(hosts, cores, color=colors), lambda v: f"{v:.2f}")
    a1.set_title("CPU (cores of 8)", fontsize=10, color=TEXT_C)
    a1.set_ylim(0, 1.6)
    label(a2, a2.bar(hosts, rss, color=colors), lambda v: f"{v:.1f}")
    a2.axhline(16, color=RIPPLED_C, linestyle="-.", linewidth=1)
    a2.text(8.4, 16.4, "rippled 16 GB", ha="right", fontsize=8, color="#4b5563")
    a2.set_title("Memory, RSS mean (GB of 64)", fontsize=10, color=TEXT_C)
    a2.set_ylim(0, 19)
    for a in (a1, a2):
        a.grid(axis="x", visible=False)
        a.tick_params(axis="x", labelsize=8)
    fig.suptitle("Resources at 250 TPS (validators v0–v4, P2P nodes p0–p3)", fontsize=11, color=TEXT_C)
    finish(fig, out, "fig8-resources.svg")
    print("fig8", [(h, round(c, 2), round(r, 1)) for h, c, r in zip(hosts, cores, rss)])


def main():
    root, out = sys.argv[1], sys.argv[2]
    os.makedirs(out, exist_ok=True)
    fig_headline(out)
    fig_landed(root, out)
    fig_interval(root, out)
    fig_late(root, out)
    fig_hold(root, out)
    fig_sizes(root, out)
    fig_accept(out)
    fig_hosts(root, out)
    print("wrote", sorted(glob.glob(os.path.join(out, "*.svg"))))


if __name__ == "__main__":
    main()
