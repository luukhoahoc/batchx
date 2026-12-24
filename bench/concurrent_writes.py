"""Characterize lost updates with two batchx processes; not a latency benchmark."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
from threading import Barrier

os.environ.setdefault("BATCHX_TELEMETRY", "0")  # bench calls stay out of `batchx stats`


def replacement(file, old, new):
    return {"file": file, "ops": [{"old": old, "new": new}]}


def trial(binary, schedule, durable):
    with tempfile.TemporaryDirectory(prefix="batchx-race-") as directory:
        root = Path(directory)
        shared = root / "shared.txt"
        shared.write_bytes(b"alpha=0\nbeta=0\n")
        barrier = Barrier(2, timeout=30)
        requests = []
        for key in ("alpha", "beta"):
            # Separate files widen the preparation window without adding other write conflicts.
            files = [f"{key}-{i}.txt" for i in range(32)]
            for file in files:
                (root / file).write_bytes(b"value=0\n" + b"_" * 16384 + b"\n")
            edits = [replacement(file, "value=0", "value=1") for file in files]
            edits.append(replacement(shared.name, f"{key}=0", f"{key}=1"))
            requests.append({"root": str(root), "edits": edits, "durable": durable})

        def apply(request):
            if schedule == "concurrent":
                barrier.wait()
            proc = subprocess.run([binary, "apply"], input=json.dumps(request),
                                  capture_output=True, text=True, timeout=30)
            result = json.loads(proc.stdout)
            assert (proc.returncode, result["status"], result["files_written"]) in {
                (0, "applied", 33), (2, "aborted", 0),
            }, (proc.returncode, result)
            for edit in request["edits"][:-1]:
                expected = (b"value=1" if proc.returncode == 0 else b"value=0") + b"\n" + b"_" * 16384 + b"\n"
                assert (root / edit["file"]).read_bytes() == expected
            return proc.returncode, sorted({error["kind"] for error in result.get("errors", [])})

        if schedule == "concurrent":
            with ThreadPoolExecutor(max_workers=2) as pool:
                replies = list(pool.map(apply, requests))
        else:
            replies = list(map(apply, requests))
        final = shared.read_bytes()
        assert final in {b"alpha=1\nbeta=1\n", b"alpha=1\nbeta=0\n", b"alpha=0\nbeta=1\n"}
        both_ok = all(code == 0 for code, _ in replies)
        preserved = final == b"alpha=1\nbeta=1\n"
        outcome = "preserved_both" if both_ok and preserved else (
            "lost_update" if both_ok else "reported_conflict")
        if not both_ok:
            assert not preserved and any(code == 0 for code, _ in replies)
            assert all(kinds and set(kinds) <= {"changed_on_disk", "file_busy"}
                       for code, kinds in replies if code != 0), replies
        return {"exit": [code for code, _ in replies], "errors": [kinds for _, kinds in replies],
                "final": final.decode(), "outcome": outcome}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--trials", type=int, default=20)
    parser.add_argument("--serial-trials", type=int, default=5)
    parser.add_argument("--require-safe", action="store_true", help="fail if any trial silently loses an edit")
    args = parser.parse_args()
    if args.trials <= 0 or args.serial_trials <= 0:
        parser.error("trial counts must be positive")
    binary = args.binary.resolve(strict=True)
    env = {"os": platform.platform(), "batchx": subprocess.check_output([binary, "--version"], text=True).strip(),
           "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}
    rows = []
    for durable in (False, True):
        for schedule, trials in (("sequential", args.serial_trials), ("concurrent", args.trials)):
            outcomes = [trial(binary, schedule, durable) for _ in range(trials)]
            counts = Counter(row["outcome"] for row in outcomes)
            if schedule == "sequential":
                assert counts == {"preserved_both": trials}
            rows.append({"schedule": schedule, "durable": durable, "counts": dict(counts), "trials": outcomes})
    print(json.dumps({"env": env, "rows": rows}, indent=2))
    return int(args.require_safe and any(row["counts"].get("lost_update", 0) for row in rows))


if __name__ == "__main__":
    raise SystemExit(main())
