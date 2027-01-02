#!/usr/bin/env python3
"""Verify fang/kurt.bundle-cert.json integrity against on-disk Fang kernels.

Checks schema, exact file set coverage, SHA-256 digests, proof counts, and
(when `fang-blood` is installed on PATH) runs `fang-blood cert-bundle --verify`.
"""

from __future__ import annotations

import hashlib
import json
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FANG_DIR = ROOT / "fang"
BUNDLE_PATH = FANG_DIR / "kurt.bundle-cert.json"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def fail(msg: str) -> None:
    print(f"ERROR: {msg}", file=sys.stderr)
    raise SystemExit(1)


def main() -> int:
    if not BUNDLE_PATH.is_file():
        fail(f"missing bundle certificate: {BUNDLE_PATH}")
    if not FANG_DIR.is_dir():
        fail(f"missing fang directory: {FANG_DIR}")

    cert = json.loads(BUNDLE_PATH.read_text(encoding="utf-8"))
    if cert.get("schema") != "fang-blood.bundle-cert/v1":
        fail(f"unexpected schema: {cert.get('schema')!r}")
    if cert.get("ok") is not True:
        fail("bundle certificate ok != true")

    disk_files = sorted(p.name for p in FANG_DIR.glob("*.fg"))
    entries = cert.get("files")
    if not isinstance(entries, list) or not entries:
        fail("bundle certificate has no file entries")

    cert_files = sorted(str(e.get("path", "")) for e in entries)
    if disk_files != cert_files:
        fail(f"file set mismatch: disk={disk_files} cert={cert_files}")

    total_vcs = 0
    for entry in entries:
        rel = entry["path"]
        fp = FANG_DIR / rel
        if not fp.is_file():
            fail(f"certified file missing on disk: {fp}")
        actual_sha = sha256_file(fp)
        expected_sha = entry.get("sha256", "")
        if actual_sha != expected_sha:
            fail(f"SHA-256 mismatch for {rel}: disk={actual_sha} cert={expected_sha}")
        if entry.get("verified") is not True:
            fail(f"{rel}: verified != true")
        if entry.get("trojan_clean") is not True:
            fail(f"{rel}: trojan_clean != true")
        vcs = int(entry.get("proved_vcs", 0))
        if vcs <= 0:
            fail(f"{rel}: proved_vcs must be > 0 (got {vcs})")
        total_vcs += vcs

    declared_total = int(cert.get("total_proved_vcs", -1))
    if total_vcs != declared_total:
        fail(f"total_proved_vcs mismatch: sum={total_vcs} declared={declared_total}")

    declared_files = int(cert.get("total_files", -1))
    if len(entries) != declared_files:
        fail(f"total_files mismatch: count={len(entries)} declared={declared_files}")

    fb = shutil.which("fang-blood")
    if fb:
        proc = subprocess.run(
            [fb, "cert-bundle", "--verify", str(BUNDLE_PATH)],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            fail(f"fang-blood cert-bundle --verify failed: {proc.stderr or proc.stdout}")
        print(f"OK: fang-blood verified {len(entries)} kernels, {total_vcs}/{declared_total} VCs")
    else:
        print(
            f"OK: structural + SHA-256 verified {len(entries)} kernels, "
            f"{total_vcs}/{declared_total} VCs (fang-blood binary not installed)"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
