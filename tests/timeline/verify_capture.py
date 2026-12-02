#!/usr/bin/env python3
import argparse
import collections
import json
import re
import struct
from pathlib import Path


def verify(path, expected_state):
    with path.open("rb") as capture:
        header = capture.read(104)
        if len(header) != 104 or header[:8] != b"PERFILE2":
            raise ValueError("unsupported perf header")
        attr_entry_size = struct.unpack_from("=Q", header, 16)[0]
        attr_offset, attr_bytes, data_offset, data_bytes = struct.unpack_from("=4Q", header, 24)
        if attr_bytes != attr_entry_size or attr_entry_size < 112:
            raise ValueError("expected one perf event attribute")
        capture.seek(attr_offset)
        attr = capture.read(attr_entry_size - 16)
        sample_type = struct.unpack_from("=Q", attr, 24)[0]
        regs_mask = struct.unpack_from("=Q", attr, 80)[0]
        field_order = (16, 0, 1, 2, 3, 7, 8, 5, 10, 12, 13, 9, 14, 15)
        supported = sum(1 << bit for bit in field_order)
        if sample_type & ~supported:
            raise ValueError("unsupported sample fields")
        capture.seek(data_offset)
        counts = collections.Counter()
        states = collections.Counter()
        lost = mismatches = invalid_tids = stack_samples = stack_bytes = consumed = 0
        while consumed < data_bytes:
            raw_header = capture.read(8)
            if len(raw_header) != 8:
                raise ValueError("truncated event header")
            kind, _, size = struct.unpack("=IHH", raw_header)
            if size < 8 or size > data_bytes - consumed:
                raise ValueError("invalid event length")
            body = capture.read(size - 8)
            if len(body) != size - 8:
                raise ValueError("truncated event")
            consumed += size
            counts[kind] += 1
            if kind == 2:
                lost += struct.unpack_from("=Q", body, 8)[0]
            if kind != 9:
                continue
            position = 0
            tid = raw = None
            has_stack = False

            def take(length):
                nonlocal position
                if length < 0 or length > len(body) - position:
                    raise ValueError("sample field outside record")
                value = body[position:position + length]
                position += length
                return value

            def u64():
                return struct.unpack("=Q", take(8))[0]

            for bit in field_order:
                if not sample_type & (1 << bit):
                    continue
                if bit == 1:
                    _, tid = struct.unpack("=II", take(8))
                elif bit == 5:
                    take(u64() * 8)
                elif bit == 10:
                    length = struct.unpack("=I", take(4))[0]
                    raw = take(length)
                elif bit == 12:
                    abi = u64()
                    if abi:
                        take(bin(regs_mask).count("1") * 8)
                elif bit == 13:
                    length = u64()
                    take(length)
                    if length:
                        dynamic = u64()
                        if dynamic > length:
                            raise ValueError("invalid user stack dynamic length")
                        has_stack = bool(dynamic)
                        stack_samples += has_stack
                        stack_bytes += length
                else:
                    take(8)
            if position != len(body) or tid is None or raw is None or len(raw) < 64:
                raise ValueError("unexpected sched sample layout")
            prev_tid = struct.unpack_from("=I", raw, 24)[0]
            state = struct.unpack_from("=Q", raw, 32)[0]
            states[state] += 1
            if tid == 0xffffffff:
                invalid_tids += 1
                if has_stack or expected_state is not None:
                    raise ValueError("stack sample has unavailable task identity")
            else:
                mismatches += tid != prev_tid
        if not counts[9] or mismatches:
            raise ValueError("no samples or sample TID differs from prev_pid")
        if expected_state is not None and set(states) != {expected_state}:
            raise ValueError("kernel filter did not select expected state")
        return {
            "file": path.name,
            "samples": counts[9],
            "lost": lost,
            "throttle": counts[5],
            "tid_mismatches": mismatches,
            "unavailable_sample_tids": invalid_tids,
            "state_counts": dict(states),
            "user_stack_samples": stack_samples,
            "stack_record_bytes": stack_bytes,
            "sample_type": hex(sample_type),
            "regs_mask": hex(regs_mask),
        }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("files", type=Path, nargs="+")
    parser.add_argument("--state", type=int)
    parser.add_argument("--script", type=Path)
    args = parser.parse_args()
    for path in args.files:
        result = verify(path, args.state)
        print(json.dumps(result, sort_keys=True))
        if result["lost"] or result["throttle"]:
            raise ValueError("capture contains lost or throttled records")
    if args.script:
        records = [record for record in args.script.read_text().split("\n\n")
                   if record.startswith("tl-sleep ")]
        if not records:
            raise ValueError("no sleep samples in perf script")
        for record in records:
            if not re.search(r"tl-sleep\s+\d+/(\d+).*prev_pid=\1\b", record):
                raise ValueError("sleep sample identity mismatch")
            if not all(frame in record for frame in (
                    "[kernel.kallsyms]", "block_c", "block_b", "block_a", " main ")):
                raise ValueError("missing kernel or no-frame-pointer user frames")
        print(json.dumps({"verified_dual_stack_samples": len(records)}))


if __name__ == "__main__":
    main()
