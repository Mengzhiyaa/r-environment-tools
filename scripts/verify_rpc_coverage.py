#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
"""Check that an isolated RET request exercises dispatch, configure and output."""

import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WITNESSES = {
    "crates/ret-jsonrpc/src/server.rs": "if handle_payload(handlers, &payload).is_err() {",
    "crates/ret/src/jsonrpc.rs": "pub fn handle_configure(",
    "crates/ret-jsonrpc/src/output.rs": "if let Err(error) = writer.write_all(&frame) {",
}


def run(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True, encoding="utf-8")


def export_hits(tools: Path, directory: Path, phase: str):
    binary = (directory / "binary.txt").read_text(encoding="utf-8")
    profile = directory / f"{phase}.profdata"
    suffix = ".exe" if sys.platform == "win32" else ""
    run(tools / f"llvm-profdata{suffix}", "merge", "-sparse", directory / f"{phase}.profraw", "-o", profile)
    report = run(tools / f"llvm-cov{suffix}", "export", binary, *(ROOT / path for path in WITNESSES),
                 f"-instr-profile={profile}", "-format=lcov")
    (directory / f"{phase}.info").write_text(report, encoding="utf-8")
    hits = {}
    for line in report.splitlines():
        if line.startswith("SF:"):
            source = line[3:].replace("\\", "/")
        elif line.startswith("DA:"):
            number, count, *_ = line[3:].split(",")
            for path in WITNESSES:
                if source.endswith(path):
                    hits[path, int(number)] = int(count)
    return hits


def verify(directory: Path, tools: Path):
    idle = export_hits(tools, directory, "idle")
    configured = export_hits(tools, directory, "configure")
    for path, marker in WITNESSES.items():
        lines = (ROOT / path).read_text(encoding="utf-8").splitlines()
        [number] = [n for n, line in enumerate(lines, 1) if marker in line]
        before, after = idle.get((path, number)), configured.get((path, number))
        print(f"{path}:{number} idle={before} configure={after}")
        if before != 0 or not after:
            raise RuntimeError(f"Missing isolated configure coverage at {path}:{number}")


if __name__ == "__main__":
    sysroot = Path(run("rustc", "--print", "sysroot").strip())
    host = next(s[6:] for s in run("rustc", "-vV").splitlines() if s.startswith("host: "))
    verify(Path(sys.argv[1]).resolve(), sysroot / "lib" / "rustlib" / host / "bin")
