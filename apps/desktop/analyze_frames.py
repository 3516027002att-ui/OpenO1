"""Inspect fixed --openo1-frames CSVs separately. Associations do not imply causation.

    python apps/desktop/analyze_frames.py scroll-check.csv scroll-copy.csv

Compare the corresponding stderr summaries for paint mode, mismatches,
resolution, scale and virtual FPS before interpreting differences across runs.
"""

import argparse
import csv
import math
from collections import defaultdict
from pathlib import Path


def read_frames(path):
    # Windows PowerShell 5.1 redirects stdout as UTF-16. Newer shells use UTF-8.
    with path.open("rb") as raw:
        encoding = "utf-16" if raw.read(2) in (b"\xff\xfe", b"\xfe\xff") else "utf-8-sig"
    with path.open(encoding=encoding, newline="") as stream:
        frames = list(csv.DictReader(stream))
    if len(frames) != 241:
        raise ValueError(f"expected 1 cold + 240 measured frames, got {len(frames)}")
    previous_seq = -1
    for i, row in enumerate(frames):
        seq = int(row["seq"])
        if int(row["frame_index"]) != i or seq <= previous_seq or int(row["first_drawn"]) != (i == 0):
            raise ValueError(f"frame sequence mismatch at index {i}")
        previous_seq = seq
        ms = float(row["cpu_work_ms"])
        if not math.isfinite(ms) or ms < 0:
            raise ValueError(f"invalid CPU time at index {i}")
        for hz in (60, 120):
            expected = str(int(ms > 1000 / hz)) if i else ""
            if row[f"over_{hz}hz"] != expected:
                raise ValueError(f"budget mismatch at index {i}")
        if int(row["commits"]) != sum(int(row[k]) for k in ("remounts", "rebuilds", "relayouts")):
            raise ValueError(f"commit count mismatch at index {i}")
    return frames[1:]


def percentile(rows, key, rank=95):
    values = sorted(float(r[key]) for r in rows if r[key] != "")
    return values[math.ceil(len(values) * rank / 100) - 1] if values else None


def cache_group(row, cache):
    hits, misses = row[f"{cache}_hits"], row[f"{cache}_misses"]
    if not hits or not misses:
        return "missing"
    if int(misses):
        return "miss"
    return "hits only" if int(hits) else "unused"


def report(frames):
    groups = defaultdict(list)
    for row in frames:
        groups["all"].append(row)
        kind = row["last_layout_commit_kind"] or ("unknown" if int(row["commits"]) else "none")
        groups[f"last layout {kind}"].append(row)
        groups["remount" if int(row["remounts"]) else "no remount"].append(row)
        groups["over 60 Hz" if int(row["over_60hz"]) else "within 60 Hz"].append(row)
        for cache in ("memo", "paint"):
            groups[f"{cache} {cache_group(row, cache)}"].append(row)

    metrics = {
        "cpu": "cpu_work_ms",
        "layout": "exclusive_layout_ms",
        "text": "exclusive_text_ms",
        "paint": "exclusive_paint_ms",
        "solver": "last_layout_solver_visits",
        "memoMiss": "memo_misses",
        "paintMiss": "paint_misses",
    }
    print("Overlapping groups. p95 by available samples, exclusive stage times in ms.")
    print(f"{'group':31} {'n':>4} {'>60Hz':>7} {'>120Hz':>7}", *(f"{k:>10}" for k in metrics))
    for label, rows in groups.items():
        rates = [sum(int(r[f"over_{hz}hz"]) for r in rows) / len(rows) for hz in (60, 120)]
        values = [percentile(rows, key) for key in metrics.values()]
        print(
            f"{label:31} {len(rows):4} {rates[0]:7.1%} {rates[1]:7.1%}",
            *(f"{v:10.2f}" if v is not None else f"{'-':>10}" for v in values),
        )
    print("Slowest measured frames (solver and layout kind refer to the last commit only)")
    keys = ["frame_index", "seq", "scroll_y", "commits", "remounts", "last_layout_commit_kind"]
    print(*keys, *metrics)
    for row in sorted(frames, key=lambda r: float(r["cpu_work_ms"]), reverse=True)[:5]:
        print(*(row[k] or "-" for k in [*keys, *metrics.values()]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", type=Path, nargs="+")
    for path in parser.parse_args().files:
        print(path)
        try:
            report(read_frames(path))
        except (OSError, csv.Error, ValueError, TypeError, KeyError) as error:
            parser.error(f"{path}: {error}")
