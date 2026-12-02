#!/usr/bin/env python3
import argparse
import collections
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import time


FIXTURES = ("c-pie", "c-exec", "c-dso", "cpp", "rust-legacy", "rust-v0")
ROOT = Path(__file__).resolve().parents[2]
SOURCES = Path(__file__).resolve().parent / "fixtures"


def run(command, env=None):
    print("+ " + " ".join(shlex.quote(str(arg)) for arg in command), file=sys.stderr)
    result = subprocess.run([str(arg) for arg in command], cwd=str(ROOT), env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            universal_newlines=True)
    if result.stderr:
        print(result.stderr, end="", file=sys.stderr)
    if result.returncode:
        if result.stdout:
            print(result.stdout, end="", file=sys.stderr)
        raise subprocess.CalledProcessError(result.returncode, command)
    return result.stdout


def compile_fixtures(directory):
    directory.mkdir(parents=True, exist_ok=True)
    cc = shlex.split(os.environ.get("CC", "cc"))
    cxx = shlex.split(os.environ.get("CXX", "c++"))
    rustc = shlex.split(os.environ.get("RUSTC", "rustc"))
    common = ["-O0", "-g0", "-fno-omit-frame-pointer", "-Wl,--build-id"]
    for name, flags in (("c-pie", ["-fPIE", "-pie"]),
                        ("c-exec", ["-fno-pie", "-no-pie"]),
                        ("c-dso", ["-fPIC", "-shared", "-DSYMBOL_DSO"])):
        run(cc + common + flags + [SOURCES / "symbols.c", "-o", directory / name])
    run(cxx + common + ["-fPIE", "-pie", SOURCES / "symbols.cpp",
                       "-o", directory / "cpp"])
    for mangling in ("legacy", "v0"):
        command = rustc + [SOURCES / "symbols.rs", "--edition=2021",
                           "--crate-name", "symbol_fixture", "-C", "opt-level=0",
                           "-C", "debuginfo=0", "-C", "force-frame-pointers=yes",
                           "-C", "symbol-mangling-version=v0",
                           "-o", directory / ("rust-" + mangling)]
        if mangling == "legacy":
            print("Rust legacy fixture uses an explicit synthetic legacy export name, not legacy codegen",
                  file=sys.stderr)
            command += ["--cfg", "legacy_export"]
        run(command)


def parse_perf(text):
    rows = []
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        match = re.fullmatch(r"\s*([0-9a-fA-F]+)\s+(.+?)\s+\((.*)\)\s*", line)
        if not match:
            raise ValueError("unexpected perf script row: " + line)
        ip, name, module = match.groups()
        offset = re.fullmatch(r"(.*)\+0x([0-9a-fA-F]+)", name)
        rows.append({"ip": int(ip, 16),
                     "name": offset.group(1) if offset else name,
                     "offset": int(offset.group(2), 16) if offset else 0,
                     "module": Path(module).name})
    return rows


def normalized_name(name, rust):
    if rust:
        return re.sub(r"::h[0-9a-fA-F]{16}$", "", name)
    return name


def compare_rows(samples, rows, raw, rust):
    pending = collections.defaultdict(collections.deque)
    for row in rows:
        pending[row["ip"]].append(row)
    mismatches = []
    checked = collections.Counter()
    for sample in samples:
        ip = int(sample["ip"], 16)
        if not pending[ip]:
            mismatches.append({"ip": sample["ip"], "field": "ip",
                               "expected": sample["ip"], "actual": "missing"})
            continue
        row = pending[ip].popleft()
        checked["ip"] += 1
        expected = {"raw_name" if raw else "name": sample["raw_name" if raw else "name"],
                    "offset": int(sample["offset"], 16),
                    "module": Path(sample["module"]).name}
        for field, value in expected.items():
            actual = row["name" if field == "raw_name" else field]
            if field == "name":
                value = normalized_name(value, rust)
                actual = normalized_name(actual, rust)
            if actual != value:
                mismatches.append({"ip": sample["ip"], "field": field,
                                   "expected": value, "actual": actual})
            else:
                checked[field] += 1
    for queue in pending.values():
        for row in queue:
            mismatches.append({"ip": hex(row["ip"]), "field": "ip",
                               "expected": "absent", "actual": "extra"})
    return {"checked": dict(checked), "mismatches": mismatches}


def perf_parity(entry, perf):
    command = [perf, "script", "--no-inline", "--ns", "--hide-call-graph",
               "-F", "ip,sym,symoff,dso", "-i", entry["perf_data"]]
    rust = Path(entry["path"]).name.startswith("rust-")
    raw = compare_rows(entry["samples"], parse_perf(run(command + ["--no-demangle"])),
                       raw=True, rust=rust)
    demangled = compare_rows(entry["samples"], parse_perf(run(command + ["--demangle"])),
                            raw=False, rust=rust)
    return {"fixture": Path(entry["path"]).name,
            "status": "failed" if raw["mismatches"] or demangled["mismatches"] else "passed",
            "raw": raw, "demangled": demangled,
            "normalization": "module basename; Rust trailing hash only; C++ names compared exactly",
            "legacy_fixture": "synthetic legacy export name, not compiler legacy codegen" if Path(entry["path"]).name == "rust-legacy" else None,
            "address": "not compared: ELF address is not a perf script output field"}


def main():
    parser = argparse.ArgumentParser(
        description="Compile ELF fixtures and check native symbol results against real perf script.")
    parser.add_argument("--build-dir", type=Path, default=ROOT / "target" / "symbol-fixtures")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--perf", action="store_true", help="require real perf script parity (no live recording)")
    mode.add_argument("--no-perf", dest="perf", action="store_false", help="skip perf baseline (default)")
    parser.set_defaults(perf=False)
    parser.add_argument("--time", action="store_true", help="measure cargo test wall time and maximum RSS using /usr/bin/time")
    args = parser.parse_args()
    directory = args.build_dir.resolve()
    compile_fixtures(directory)
    report_path = directory / "native-symbol-report.json"
    if report_path.exists():
        report_path.unlink()
    env = os.environ.copy()
    env["SYMBOL_FIXTURES_DIR"] = str(directory)
    env["SYMBOL_REPORT_PATH"] = str(report_path)
    command = ["cargo", "test", "--test", "native_symbols", "fixture_symbol_report", "--", "--exact"]
    timing_path = directory / "test-timing.json"
    if args.time:
        command = ["/usr/bin/time", "-f", '{"wall_seconds":%e,"max_rss_kib":%M}',
                   "-o", timing_path] + command
    start = time.monotonic()
    output = run(command, env=env)
    print(output, end="", file=sys.stderr)
    wall = time.monotonic() - start
    if not report_path.is_file():
        raise ValueError("fixture_symbol_report did not produce " + str(report_path))
    entries = json.loads(report_path.read_text())
    if (not isinstance(entries, list) or len(entries) != len(FIXTURES)
            or {Path(entry["path"]).name for entry in entries} != set(FIXTURES)):
        raise ValueError("native report must contain all six ELF fixtures exactly once")
    for entry in entries:
        if not entry["samples"]:
            raise ValueError("empty native sample report: " + entry["path"])
        if not Path(entry["perf_data"]).is_file():
            raise ValueError("missing generated perf.data: " + entry["perf_data"])
        for sample in entry["samples"]:
            for field in ("ip", "address", "offset"):
                int(sample[field], 16)
            for field in ("name", "raw_name", "module"):
                if not sample[field]:
                    raise ValueError("empty " + field + " in " + entry["path"])
    result = {"native": "passed", "report": str(report_path),
              "test_wall_seconds": round(wall, 3),
              "measurement_scope": "cargo test subprocess, including any compilation"}
    if args.time:
        result["timing"] = json.loads(timing_path.read_text())
    if args.perf:
        perf = shutil.which("perf")
        if perf is None:
            result["perf"] = {"status": "skipped", "reason": "perf executable unavailable"}
            print(json.dumps(result, sort_keys=True))
            return 1
        result["perf"] = [perf_parity(entry, perf) for entry in entries]
    else:
        result["perf"] = {"status": "skipped", "reason": "--perf not requested"}
    print(json.dumps(result, sort_keys=True))
    return int(args.perf and any(item["status"] != "passed" for item in result["perf"]))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        print("symbol_check: " + str(error), file=sys.stderr)
        sys.exit(1)
