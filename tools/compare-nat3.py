"""Paired Windows EasyTier NAT3 trials. See docs/NAT3-验收.md."""
import argparse
from concurrent.futures import ProcessPoolExecutor, as_completed
from contextlib import ExitStack, redirect_stdout
import csv
import hashlib
from pathlib import Path
import runpy
import statistics
import subprocess
import sys

LAB = runpy.run_path(str(Path(__file__).with_name("test-nat3.py")))
CASES = {
    # name: (STUN response policy, added RTT in ms, loss in percent)
    "limited": ("limited", 0, 0),
    "limited_wan": ("limited", 120, 3),
    "all": ("all", 0, 0),
    "all_wan": ("all", 120, 3),
    "blocked": ("limited", 0, 0),
}


def trial(args, case, version, seed):
    args.bin = getattr(args, version)
    args.stun, args.rtt_ms, args.loss = CASES[case]
    args.block = case == "blocked"
    if args.block:
        args.timeout = 12
    name = f"{case}-{version}-{seed:03d}.log"
    row = dict(case=case, version=version, seed=seed, result="ERROR",
               seconds="", direct_s="", first_punch_s="", log=name)
    with (args.output / name).open("x", encoding="utf-8") as log, redirect_stdout(log), ExitStack() as stack:
        lab = LAB["Lab"](args, stack, seed)
        try:
            seconds = lab.run()
            row["result"] = "PASS"
            if seconds is not None:
                row["seconds"] = round(seconds, 3)
                row["direct_s"] = round(lab.direct_s, 3)
        except RuntimeError as exc:
            # Do not turn a failed launch or a missing NAT into a punching failure.
            if (not args.block and lab.both_nat3 and all(lab.stats[f"out_{i}"] for i in (0, 1))
                    and isinstance(exc, LAB["PunchTimeout"])):
                row["result"] = "TIMEOUT"
            print(exc)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            print(exc)
        if lab.first_punch_s is not None:
            row["first_punch_s"] = round(lab.first_punch_s, 3)
        for key in ["stun_0", "stun_1", "out_0", "out_1", "sent_0", "sent_1", "filtered", "lost", "blocked"]:
            row[key] = lab.stats[key]
        print(row)
    return row


def describe(folder):
    core = folder / "easytier-core.exe"
    version = subprocess.check_output([str(core), "--version"], timeout=10).decode().strip()
    return f"{version} sha256={hashlib.sha256(core.read_bytes()).hexdigest()}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original", required=True, type=Path)
    parser.add_argument("--patched", required=True, type=Path)
    parser.add_argument("--coord-bin", type=Path, help="Shared coordinator, default is --original")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--timeout", type=int, default=30)
    parser.add_argument("--cases", nargs="+", choices=list(CASES), default=list(CASES))
    args = parser.parse_args()
    if sys.platform != "win32" or min(args.jobs, args.rounds, args.timeout) < 1:
        parser.error("Windows and positive jobs, rounds, timeout required")
    if len(set(args.cases)) != len(args.cases):
        parser.error("duplicate cases")
    args.flags = LAB["direct_flags"]()
    args.coord_bin = args.coord_bin or args.original
    versions = ("original", "patched")
    binaries = [describe(getattr(args, v)) for v in versions]
    if binaries[0] == binaries[1]:
        parser.error("identical EasyTier binaries")
    if (args.original / "easytier-cli.exe").read_bytes() != (args.patched / "easytier-cli.exe").read_bytes():
        parser.error("use the same CLI in both folders")
    args.output.mkdir(parents=True, exist_ok=False)
    header = [f"{v} {b}" for v, b in zip(versions, binaries)]
    header.append(f"coordinator={describe(args.coord_bin)} timeout={args.timeout}s jobs={args.jobs} rounds={args.rounds}")
    (args.output / "versions.txt").write_text("\n".join(header) + "\n", encoding="utf-8")
    print("\n".join(header), flush=True)
    # Interleave versions, exchanging their launch order from seed to seed.
    tasks = [(case, version, seed)
             for seed in range(args.rounds)
             for case in args.cases if case != "blocked" or seed == 0
             for version in (versions if seed % 2 == 0 else versions[::-1])]
    rows = []
    with (args.output / "trials.csv").open("x", newline="", encoding="utf-8") as out, \
            ProcessPoolExecutor(max_workers=args.jobs) as pool:
        pending = [pool.submit(trial, args, *task) for task in tasks]
        for done in as_completed(pending):
            row = done.result()
            if not rows:
                writer = csv.DictWriter(out, fieldnames=row.keys())
                writer.writeheader()
            rows.append(row)
            writer.writerow(row)
            out.flush()
            if len(rows) % 20 == 0:
                print(f"{len(rows)}/{len(tasks)} completed", flush=True)
    summary = []
    for case in args.cases:
        for v in versions:
            group = [row for row in rows if row["case"] == case and row["version"] == v]
            ok = [row for row in group if row["result"] == "PASS"]
            errors = sum(row["result"] == "ERROR" for row in group)
            times = [row["direct_s"] for row in ok if row["direct_s"] != ""]
            full = [row["seconds"] for row in ok if row["seconds"] != ""]
            detail = ""
            if times:
                detail = (f" direct_median={statistics.median(times):.3f}s"
                          f" full_median={statistics.median(full):.3f}s"
                          f" direct_3s={sum(t <= 3 for t in times)} direct_10s={sum(t <= 10 for t in times)}")
            summary.append(f"{case:13} {v:9} pass={len(ok)}/{len(group)} errors={errors}{detail}")
    print("\n".join(summary))
    (args.output / "summary.txt").write_text("\n".join(summary)+"\n", encoding="utf-8")
    return int(any(r["result"] == "ERROR" or (r["version"] == "patched" and r["result"] != "PASS")
                   for r in rows))


if __name__ == "__main__":
    sys.exit(main())
