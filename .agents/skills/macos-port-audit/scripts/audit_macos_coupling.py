#!/usr/bin/env python3
"""Deterministic auditor for macOS-specific coupling in Midulive Rust sources."""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

PATTERNS: dict[str, re.Pattern[str]] = {
    "objc2": re.compile(r"\bobjc2(?:_[a-z0-9_]+)?\b"),
    "dispatch2": re.compile(r"\bdispatch2\b"),
    "platform_crate": re.compile(r"\bplatform::|\bmidulive_platform\b"),
    "rustix": re.compile(r"\brustix\b"),
    "apple_frameworks": re.compile(
        r"\b(Metal|MTL[A-Z]\w+|IOSurface|CVPixelBuffer|CMSampleBuffer|"
        r"VideoToolbox|VTCompression|AudioToolbox|ScreenCaptureKit|SCStream|"
        r"AVFoundation|CoreGraphics|CoreImage|CoreMedia|CoreVideo|WKWebView|"
        r"NSObject|NSApplication|NSWindow|VNGeneratePersonSegmentation)\b"
    ),
    "cfg_os": re.compile(r"#\[cfg\([^\]]*target_os[^\]]*\)\]"),
}


def scan_file(path: Path, root: Path) -> dict:
    text = path.read_text(encoding="utf-8", errors="replace")
    hits: dict[str, int] = {}
    for name, pattern in PATTERNS.items():
        count = len(pattern.findall(text))
        if count:
            hits[name] = count
    lines = text.count("\n") + 1
    total_hits = sum(v for k, v in hits.items() if k != "cfg_os")
    return {
        "file": path.relative_to(root).as_posix(),
        "lines": lines,
        "coupled": total_hits > 0,
        "coupling_hits": total_hits,
        "breakdown": hits,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Audit macOS coupling in Rust files.")
    parser.add_argument(
        "--path",
        default="src",
        help="Relative directory to scan (default: src)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="Output JSON report",
    )
    args = parser.parse_args()

    root = Path.cwd()
    target = (root / args.path).resolve()
    if not target.exists():
        print(f"Error: path not found: {target}", file=sys.stderr)
        return 1

    rs_files = sorted(target.rglob("*.rs"))
    results = [scan_file(f, root) for f in rs_files]

    portable = [r for r in results if not r["coupled"]]
    coupled = sorted(
        [r for r in results if r["coupled"]],
        key=lambda r: r["coupling_hits"],
        reverse=True,
    )

    summary = {
        "scanned_path": args.path,
        "total_files": len(results),
        "portable_files": len(portable),
        "coupled_files": len(coupled),
        "portable_pct": round((len(portable) / len(results) * 100), 1) if results else 0.0,
        "total_coupling_hits": sum(r["coupling_hits"] for r in coupled),
        "top_coupled": coupled[:15],
        "portable_list": [r["file"] for r in portable],
    }

    if args.as_json:
        print(json.dumps(summary, indent=2, ensure_ascii=False))
        return 0

    print(f"=== Midulive macOS Coupling Audit ({args.path}) ===")
    print(
        f"Files: {summary['total_files']} total | "
        f"{summary['portable_files']} portable ({summary['portable_pct']}%) | "
        f"{summary['coupled_files']} macOS-coupled | "
        f"{summary['total_coupling_hits']} total hits"
    )
    print("\nTop coupled files:")
    for item in summary["top_coupled"]:
        cats = ", ".join(f"{k}={v}" for k, v in item["breakdown"].items())
        print(f"  {item['coupling_hits']:4d}  {item['file']} ({item['lines']}L) [{cats}]")

    print(f"\nPortable files ({len(portable)}):")
    for f in summary["portable_list"][:25]:
        print(f"  [OK] {f}")
    if len(portable) > 25:
        print(f"  ... y {len(portable) - 25} archivos más (usa --json para ver todos)")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
