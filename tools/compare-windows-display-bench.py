"""Compare capture settings and NVENC presets within each Windows benchmark report."""

import argparse
import collections
import json
import math
from pathlib import Path
import statistics


def distribution(rows, name):
    values = [row[name] for row in rows if row.get(name) is not None and math.isfinite(row[name])]
    if values:
        return {"runs": len(values), "min": min(values), "median": statistics.median(values), "max": max(values)}
    return None


def compare(path):
    with path.open(encoding="utf-8-sig") as source:
        rows = [json.loads(line) for line in source if line.strip()]
    environment = [r for r in rows if r["kind"] == "environment"]
    if len(environment) != 1:
        raise ValueError(f"{path} must contain one benchmark session")
    sessions = collections.defaultdict(lambda: collections.defaultdict(list))
    quality = collections.defaultdict(lambda: collections.defaultdict(list))
    for row in rows:
        if row["kind"] not in ("capture", "quality"):
            continue
        format_key = (row["codec"], row["width"], row["height"], row["fpsTarget"])
        budget = row["bitrateTargetMbps"]
        if row["kind"] == "capture":
            # R1/R2 used the normal encoder admission policy in every capture.
            admission = row.get("encoderMaxInFlight", 0)
            sessions[(*format_key, budget, row["display"])][(row["mode"], row["preset"], admission)].append(row)
        else:
            # The second protocol measures after a warmup. Never compare it to a cold run.
            quality[(*format_key, row.get("warmupSec", 0), row.get("durationSec"))][(row["preset"], budget)].append(row)

    captures = []
    for (codec, width, height, fps, budget, display), runs in sessions.items():
        for (mode, preset, admission), samples in runs.items():
            capture = {"codec": codec, "size": [width, height], "fpsTarget": fps, "targetMbps": budget,
                       "display": display, "mode": mode, "preset": preset, "encoderMaxInFlight": admission,
                       "completed": len(samples)}
            matched = [row for row in samples if row.get("encoderPtsMatched") is not False]
            if any("encoderPtsMatched" in row for row in samples):
                capture["encoderPtsMatchedRuns"] = sum(row.get("encoderPtsMatched") is True for row in samples)
            for metric in ("sceneDrawFps", "uniqueDesktopFps", "encodedFps", "captureAgeP95ms",
                           "uniqueIntervalP95ms", "actualMbps", "repeats"):
                capture[metric] = distribution(samples, metric)
            capture["encoderP95ms"] = distribution(matched, "encoderP95ms")
            for metric in ("encoderInputFps", "rawQueueOverruns", "droppedBeforeEncoder", "peakInFlight",
                           "sourceToEncoderInputP95ms", "taggedEncodedFrames"):
                if any(metric in row for row in samples):
                    capture[metric] = distribution(samples, metric)
            if any("uniqueEncodedFps" in row for row in samples):
                # A frame age from partially tagged output cannot describe the whole run.
                tagged = [row for row in matched if row.get("uniqueEncodedFps") is not None]
                for metric in ("uniqueEncodedFps", "presentToEncodedP95ms"):
                    capture[metric] = distribution(tagged, metric)
            captures.append(capture)
    nearest = []
    for (codec, width, height, fps, warmup, duration), runs in quality.items():
        budgets = []
        for (preset, budget), samples in runs.items():
            budgets.append({"preset": preset, "targetMbps": budget, "runs": len(samples),
                            "mbps": distribution(samples, "actualMbps")["median"],
                            "lumaPsnrDb": distribution(samples, "lumaPsnrDb")})
        p1 = [g for g in budgets if g["preset"] == "p1"]
        p3 = [g for g in budgets if g["preset"] == "p3"]
        if not p1 or not p3:
            continue
        pair = min(((a, b) for a in p1 for b in p3), key=lambda p: abs(p[0]["mbps"] - p[1]["mbps"]))
        nearest.append({"codec": codec, "size": [width, height], "fpsTarget": fps, "warmupSec": warmup,
                        "durationSec": duration, "closestActualRates": pair,
                        "actualMbpsDifference": round(pair[1]["mbps"] - pair[0]["mbps"], 4),
                        "allPresets": budgets})
    return {"file": path.name, "environment": environment[0], "capture": captures, "quality": nearest,
            "startup": [r for r in rows if r["kind"] == "startup"],
            "idle": [r for r in rows if r["kind"] == "idle"],
            "errors": [r for r in rows if r["kind"] in ("error", "caseError")]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", type=Path, nargs="+")
    args = parser.parse_args()
    print(json.dumps([compare(p) for p in args.reports], indent=2, ensure_ascii=False, allow_nan=False))
