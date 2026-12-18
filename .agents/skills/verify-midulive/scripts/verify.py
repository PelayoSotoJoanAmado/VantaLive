#!/usr/bin/env python3
"""Deterministic verification harness for Midulive Windows Port."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import struct
import subprocess
import sys
import time
from pathlib import Path


def cargo_env() -> dict[str, str]:
    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.exists():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    return env


def run_cmd(cmd: list[str], env: dict[str, str], cwd: Path) -> tuple[int, str, float]:
    t0 = time.monotonic()
    resolved = list(cmd)
    if resolved and resolved[0] == "cargo":
        cargo_exe = shutil.which("cargo", path=env.get("PATH"))
        if cargo_exe:
            resolved[0] = cargo_exe
    proc = subprocess.run(
        resolved,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    return proc.returncode, proc.stdout, round(time.monotonic() - t0, 2)


def inspect_mp4_boxes(path: Path) -> dict:
    """Deterministically verifies ISO BMFF MP4 structure (ftyp, moov, mdat, avc1, mp4a)."""
    data = path.read_bytes()
    top_boxes: list[str] = []
    offset = 0
    while offset + 8 <= len(data):
        size, btype = struct.unpack(">I4s", data[offset : offset + 8])
        tag = btype.decode("ascii", errors="replace")
        if size == 1 and offset + 16 <= len(data):
            size = struct.unpack(">Q", data[offset + 8 : offset + 16])[0]
        elif size == 0:
            size = len(data) - offset
        if size < 8 or offset + size > len(data):
            break
        top_boxes.append(tag)
        offset += size

    return {
        "path": path.as_posix(),
        "size_bytes": len(data),
        "top_boxes": top_boxes,
        "has_ftyp": "ftyp" in top_boxes,
        "has_moov": "moov" in top_boxes,
        "has_mdat": "mdat" in top_boxes,
        "has_avc1": b"avc1" in data,
        "has_mp4a": b"mp4a" in data,
    }


def step_doctor(root: Path, env: dict[str, str]) -> dict:
    rc, ver_out, dt = run_cmd(["cargo", "--version"], env, root)
    if rc != 0:
        return {"ok": False, "step": "doctor", "error": "cargo not found", "output": ver_out}
    clippy_cmd = [
        "cargo",
        "clippy",
        "-p",
        "midulive-platform",
        "--all-targets",
        "--",
        "-D",
        "clippy::undocumented_unsafe_blocks",
    ]
    rc2, clippy_out, dt2 = run_cmd(clippy_cmd, env, root)
    return {
        "ok": rc2 == 0,
        "step": "doctor",
        "cargo": ver_out.strip(),
        "clippy_secs": dt2,
        "total_secs": round(dt + dt2, 2),
        "output_tail": clippy_out.splitlines()[-10:],
    }


def step_unit(root: Path, env: dict[str, str]) -> dict:
    rc, out, dt = run_cmd(["cargo", "test", "--workspace", "--quiet"], env, root)
    summary_lines = [l for l in out.splitlines() if "test result:" in l or "FAILED" in l]
    return {
        "ok": rc == 0,
        "step": "unit",
        "secs": dt,
        "summary": summary_lines,
        "output_tail": out.splitlines()[-15:] if rc != 0 else [],
    }


def step_drive(root: Path, env: dict[str, str], evidence_dir: Path, display: bool, secs: int) -> dict:
    run_dir = evidence_dir / ("av-display" if display else "synthetic-gpu")
    if run_dir.exists():
        shutil.rmtree(run_dir)
    run_dir.mkdir(parents=True, exist_ok=True)

    cmd = ["cargo", "run", "--quiet", "--", "--selftest", "--secs", str(secs), "--out", str(run_dir)]
    if display:
        cmd.append("--display")

    rc, out, dt = run_cmd(cmd, env, root)
    mp4s = sorted(run_dir.glob("*.mp4"))
    mp4_check = inspect_mp4_boxes(mp4s[-1]) if mp4s else None

    tracks_ok = False
    if mp4_check:
        tracks_ok = (
            mp4_check["has_ftyp"]
            and mp4_check["has_moov"]
            and mp4_check["has_mdat"]
            and mp4_check["has_avc1"]
            and (mp4_check["has_mp4a"] if display else True)
        )

    ok = rc == 0 and mp4_check is not None and tracks_ok
    selftest_lines = [
        l for l in out.splitlines()
        if l.startswith(("GPU:", "Capture:", "Audio:", "Encoder:", "Selftest OK:", "[ERROR]", "[WARN]"))
    ]
    return {
        "ok": ok,
        "step": "drive-av" if display else "drive-synthetic",
        "secs": dt,
        "runtime_log": selftest_lines,
        "mp4": mp4_check,
        "output_tail": out.splitlines()[-15:] if not ok else [],
    }


def step_smoke_ui(root: Path, env: dict[str, str], evidence_dir: Path, secs: int) -> dict:
    run_dir = evidence_dir / "smoke-ui"
    if run_dir.exists():
        shutil.rmtree(run_dir)
    run_dir.mkdir(parents=True, exist_ok=True)

    cmd = ["cargo", "run", "--quiet", "--", "--smoke-ui", "--secs", str(secs), "--out", str(run_dir)]
    rc, out, dt = run_cmd(cmd, env, root)
    mp4s = sorted(run_dir.glob("*.mp4"))
    mp4_check = inspect_mp4_boxes(mp4s[-1]) if mp4s else None

    tracks_ok = False
    if mp4_check:
        tracks_ok = (
            mp4_check["has_ftyp"]
            and mp4_check["has_moov"]
            and mp4_check["has_mdat"]
            and mp4_check["has_avc1"]
            and mp4_check["has_mp4a"]
        )

    ok = rc == 0 and mp4_check is not None and tracks_ok
    runtime_lines = [
        l for l in out.splitlines()
        if l.startswith(("Smoke UI OK:", "[ERROR]", "[WARN]"))
    ]
    return {
        "ok": ok,
        "step": "smoke-ui",
        "secs": dt,
        "runtime_log": runtime_lines,
        "mp4": mp4_check,
        "output_tail": out.splitlines()[-15:] if not ok else [],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Verify Midulive Windows port end to end.")
    parser.add_argument("--doctor", action="store_true", help="Check toolchain and clippy unsafe docs")
    parser.add_argument("--unit", action="store_true", help="Run workspace unit tests")
    parser.add_argument("--drive-synthetic", action="store_true", help="Record 2s synthetic GPU MP4")
    parser.add_argument("--drive-av", action="store_true", help="Record 3s real DXGI+WASAPI A/V MP4")
    parser.add_argument("--smoke-ui", action="store_true", help="Drive native Win32 UI 3s live preview + A/V MP4 recording")
    parser.add_argument("--all", action="store_true", help="Run doctor + unit + drive-av + smoke-ui")
    parser.add_argument(
        "--evidence-dir",
        default="dist/verify-evidence",
        help="Directory where proof artifacts are kept (default: dist/verify-evidence)",
    )
    args = parser.parse_args()

    if not any([args.doctor, args.unit, args.drive_synthetic, args.drive_av, args.smoke_ui, args.all]):
        args.all = True

    root = Path.cwd()
    env = cargo_env()
    evidence_dir = (root / args.evidence_dir).resolve()
    evidence_dir.mkdir(parents=True, exist_ok=True)

    steps: list[dict] = []
    if args.all or args.doctor:
        steps.append(step_doctor(root, env))
    if args.all or args.unit:
        steps.append(step_unit(root, env))
    if args.drive_synthetic:
        steps.append(step_drive(root, env, evidence_dir, display=False, secs=2))
    if args.all or args.drive_av:
        steps.append(step_drive(root, env, evidence_dir, display=True, secs=3))
    if args.all or args.smoke_ui:
        steps.append(step_smoke_ui(root, env, evidence_dir, secs=3))

    overall_ok = all(s["ok"] for s in steps)
    report = {
        "ok": overall_ok,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "evidence_dir": evidence_dir.as_posix(),
        "steps": steps,
    }
    report_path = evidence_dir / "verify-report.json"
    report_path.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")

    print(f"=== Midulive Windows Verification: {'PASS' if overall_ok else 'FAIL'} ===")
    for s in steps:
        status = "PASS" if s["ok"] else "FAIL"
        print(f"  [{status}] {s['step']}")
        if s["step"].startswith("drive-") or s["step"] == "smoke-ui":
            for line in s.get("runtime_log", []):
                print(f"         {line}")
            if s.get("mp4"):
                m = s["mp4"]
                print(
                    f"         MP4 boxes={m['top_boxes']} avc1={m['has_avc1']} "
                    f"mp4a={m['has_mp4a']} size={m['size_bytes']}B"
                )
        elif not s["ok"]:
            for line in s.get("output_tail", []):
                print(f"         {line}")
    print(f"Evidence report: {report_path}")
    return 0 if overall_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
