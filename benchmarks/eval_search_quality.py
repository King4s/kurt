#!/usr/bin/env python3
"""Benchmark Kurt search quality & p95 latency: normal vs fast=true.

Measures hits@3, top-3 overlap, stale decision count, payload size, p50/p95/max
latency, and (optionally) client restart routing consistency.

Uses only the Python standard library.
"""

from __future__ import annotations

import argparse
import http.server
import json
import math
import os
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


def percentile(values: List[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    rank = max(0, min(len(ordered) - 1, math.ceil((pct / 100.0) * len(ordered)) - 1))
    return round(ordered[rank], 2)


def post_json(
    base_url: str,
    api_key: str,
    path: str,
    payload: Dict[str, Any],
    timeout_s: float = 20.0,
) -> Tuple[int, Dict[str, Any], float, int]:
    url = f"{base_url.rstrip('/')}{path}"
    raw_req = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=raw_req,
        method="POST",
        headers={"Content-Type": "application/json", "x-api-key": api_key},
    )
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=timeout_s) as resp:
        raw_resp = resp.read()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        data = json.loads(raw_resp.decode("utf-8"))
        return resp.status, data, elapsed_ms, len(raw_resp)


def extract_paths(resp: Dict[str, Any], k: int = 3) -> List[str]:
    paths: List[str] = []
    for item in (resp.get("results") or [])[:k]:
        doc = item.get("document") or {}
        path = doc.get("source_path") or item.get("source_path") or ""
        if path:
            paths.append(str(path))
    return paths


def has_hit_at_k(resp: Dict[str, Any], expected_terms: List[str], k: int = 3) -> bool:
    if not expected_terms:
        return False
    haystack_parts: List[str] = []
    for item in (resp.get("results") or [])[:k]:
        haystack_parts.append(str(item.get("chunk_text") or ""))
        haystack_parts.append(str((item.get("document") or {}).get("source_path") or ""))
    haystack = " ".join(haystack_parts).lower()
    return all(term.lower() in haystack for term in expected_terms)


def run_benchmark(
    api_url: str,
    api_key: str,
    queries: List[Dict[str, Any]],
) -> Dict[str, Any]:
    base = api_url.rstrip("/")
    if not base.endswith("/api/agent"):
        base = f"{base}/api/agent"

    mode_stats: Dict[str, Dict[str, Any]] = {
        "normal": {"hits": 0, "latencies": [], "bytes": [], "top3": {}},
        "fast": {"hits": 0, "latencies": [], "bytes": [], "top3": {}},
    }
    stale_decisions = 0
    decision_errors = 0

    for item in queries:
        qid = item["id"]
        query = item["query"]
        project = item.get("project")
        expected = item.get("expected_terms") or []

        for mode, is_fast in (("normal", False), ("fast", True)):
            body: Dict[str, Any] = {"query": query, "limit": 3}
            if project:
                body["project"] = project
            if is_fast:
                body["fast"] = True
            _, data, ms, nbytes = post_json(base, api_key, "/knowledge/search", body)
            if has_hit_at_k(data, expected, k=3):
                mode_stats[mode]["hits"] += 1
            mode_stats[mode]["latencies"].append(ms)
            mode_stats[mode]["bytes"].append(nbytes)
            mode_stats[mode]["top3"][qid] = extract_paths(data, k=3)

        db_body: Dict[str, Any] = {"topic": query, "limit": 5}
        if project:
            db_body["project"] = project
        try:
            _, ddata, _, _ = post_json(base, api_key, "/decisions", db_body)
            stale_decisions += int(ddata.get("stale_count") or 0)
        except Exception:
            decision_errors += 1

    overlaps: List[float] = []
    for item in queries:
        qid = item["id"]
        s_norm = set(mode_stats["normal"]["top3"].get(qid, []))
        s_fast = set(mode_stats["fast"]["top3"].get(qid, []))
        union = s_norm | s_fast
        overlaps.append(len(s_norm & s_fast) / len(union) if union else 1.0)

    n = max(len(queries), 1)
    summary: Dict[str, Any] = {
        "queries": len(queries),
        "stale_decisions": stale_decisions,
        "decision_errors": decision_errors,
        "top3_overlap_avg": round(sum(overlaps) / len(overlaps), 3) if overlaps else 0.0,
        "modes": {},
    }
    for mode in ("normal", "fast"):
        st = mode_stats[mode]
        lats = st["latencies"]
        szs = st["bytes"]
        summary["modes"][mode] = {
            "hits_at_3": st["hits"],
            "hit_rate": round(st["hits"] / n, 3),
            "latency_p50_ms": percentile(lats, 50),
            "latency_p95_ms": percentile(lats, 95),
            "latency_max_ms": round(max(lats), 2) if lats else 0.0,
            "payload_bytes_avg": round(sum(szs) / len(szs), 1) if szs else 0.0,
            "payload_bytes_max": max(szs) if szs else 0,
        }
    return summary


def check_restart_consistency(
    kurt_bin: str,
    api_url: str,
    api_key: str,
) -> Dict[str, Any]:
    env = os.environ.copy()
    env["KURT_API_URL"] = api_url
    env["KURT_API_KEY"] = api_key
    env["KURT_CONFIG"] = "/nonexistent-kurt-bench.toml"
    env["KURT_PROJECT_ALIASES"] = json.dumps({"app": "App", "apple": "Apple"})

    samples = [
        ["search", "apple notes"],
        ["decisions", "apple print", "--limit", "5"],
    ]
    mismatches = 0
    for args in samples:
        runs = []
        for _ in range(2):
            proc = subprocess.run(
                [kurt_bin, *args],
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            if proc.returncode != 0:
                return {"checked": True, "ok": False, "error": proc.stderr.strip()[:200]}
            runs.append(proc.stdout.strip())
        if runs[0] != runs[1]:
            mismatches += 1
    return {"checked": True, "ok": mismatches == 0, "mismatches": mismatches}


def start_stub_server(queries: List[Dict[str, Any]]) -> Tuple[http.server.ThreadingHTTPServer, str]:
    by_query = {q["query"]: q for q in queries}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length else b"{}"
            body = json.loads(raw.decode("utf-8"))
            if self.path == "/api/agent/knowledge/search":
                qtext = body.get("query", "")
                spec = by_query.get(qtext, {})
                terms = " ".join(spec.get("expected_terms") or ["note"])
                qid = spec.get("id", "q00")
                if not body.get("fast", False):
                    time.sleep(0.008)
                resp = {
                    "results": [
                        {
                            "id": 1,
                            "chunk_text": f"Matched terms: {terms} for {qtext}",
                            "document": {"source_path": f"docs/{qid}.md"},
                        },
                        {
                            "id": 2,
                            "chunk_text": "Secondary supporting excerpt",
                            "document": {"source_path": f"docs/{qid}-alt.md"},
                        },
                    ],
                    "total": 2,
                }
            elif self.path == "/api/agent/decisions":
                stale = 1 if "stale" in (body.get("topic") or "").lower() else 0
                resp = {
                    "topic": body.get("topic"),
                    "project": body.get("project"),
                    "count": 1,
                    "stale_count": stale,
                    "decisions": [{"id": 1, "version": 1, "stale": bool(stale)}],
                    "brief_markdown": "# Decision Brief",
                }
            else:
                resp = {"ok": True}
            encoded = json.dumps(resp).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}"


def render_markdown(report: Dict[str, Any]) -> str:
    lines = [
        f"# Kurt Search Quality & Latency Benchmark ({report['queries']} queries)",
        "",
        "| Mode | Hits@3 | Hit rate | p50 (ms) | p95 (ms) | Max (ms) | Avg bytes | Max bytes |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for mode in ("normal", "fast"):
        m = report["modes"][mode]
        lines.append(
            f"| {mode} | {m['hits_at_3']}/{report['queries']} | {m['hit_rate']:.3f} | "
            f"{m['latency_p50_ms']:.2f} | {m['latency_p95_ms']:.2f} | {m['latency_max_ms']:.2f} | "
            f"{m['payload_bytes_avg']:.1f} | {m['payload_bytes_max']} |"
        )
    lines.extend(
        [
            "",
            f"- Top-3 overlap (normal vs fast): `{report['top3_overlap_avg']:.3f}`",
            f"- Stale decisions observed: `{report['stale_decisions']}` (errors: `{report['decision_errors']}`)",
        ]
    )
    rc = report.get("restart_consistency")
    if rc and rc.get("checked"):
        lines.append(f"- Restart consistency: `ok={rc['ok']}` (mismatches: `{rc.get('mismatches', 'n/a')}`)")
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Evaluate Kurt normal vs fast=true search quality and p95 latency.")
    parser.add_argument("--api-url", default=os.environ.get("KURT_API_URL", ""))
    parser.add_argument("--api-key", default=os.environ.get("KURT_API_KEY", ""))
    parser.add_argument("--queries", default=str(Path(__file__).with_name("queries_20.json")))
    parser.add_argument("--kurt-bin", default="")
    parser.add_argument("--json-out", default="")
    parser.add_argument("--self-test", action="store_true", help="Run offline against a local loopback stub server.")
    args = parser.parse_args()

    queries = json.loads(Path(args.queries).read_text(encoding="utf-8"))
    server: Optional[http.server.ThreadingHTTPServer] = None
    try:
        if args.self_test:
            server, api_url = start_stub_server(queries)
            api_key = "test-dummy-key"
        else:
            api_url = args.api_url
            api_key = args.api_key
            if not api_url or not api_key:
                print("ERROR: set --api-url/--api-key or pass --self-test", file=sys.stderr)
                return 2

        report = run_benchmark(api_url, api_key, queries)
        if args.kurt_bin:
            report["restart_consistency"] = check_restart_consistency(args.kurt_bin, api_url, api_key)
        else:
            report["restart_consistency"] = {"checked": False}

        print(render_markdown(report))
        if args.json_out:
            Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        if args.self_test:
            assert report["modes"]["normal"]["hits_at_3"] == len(queries)
            assert report["modes"]["fast"]["hits_at_3"] == len(queries)
            assert report["top3_overlap_avg"] == 1.0
            assert report["stale_decisions"] >= 1
            if args.kurt_bin:
                assert report["restart_consistency"]["ok"] is True
        return 0
    finally:
        if server is not None:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    sys.exit(main())
