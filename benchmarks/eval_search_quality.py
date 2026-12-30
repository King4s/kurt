#!/usr/bin/env python3
"""Benchmark Kurt search quality & p95 latency: normal vs fast=true.

Measures single-chunk hits@3 separately from pooled cross-chunk term coverage,
optional expected source/chunk/span matching, active reranking vs fallback,
alternating-order repeated rounds with warm-up, payload size, p50/p95/max
latency, and request-level client restart routing consistency.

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


def item_source_path(item: Dict[str, Any]) -> str:
    doc = item.get("document") or {}
    return str(doc.get("source_path") or item.get("source_path") or "")


def extract_paths(resp: Dict[str, Any], k: int = 3) -> List[str]:
    paths: List[str] = []
    for item in (resp.get("results") or [])[:k]:
        path = item_source_path(item)
        if path:
            paths.append(path)
    return paths


def source_matches(actual_path: str, expected_source: str) -> bool:
    norm_actual = actual_path.replace("\\", "/")
    norm_expected = expected_source.replace("\\", "/")
    return (
        norm_actual == norm_expected
        or norm_actual.endswith(f"/{norm_expected}")
        or norm_actual.endswith(norm_expected)
    )


def has_expected_source_at_k(resp: Dict[str, Any], expected_source: str, k: int = 3) -> bool:
    if not expected_source:
        return False
    return any(
        source_matches(item_source_path(item), expected_source)
        for item in (resp.get("results") or [])[:k]
    )


def has_pooled_term_coverage(resp: Dict[str, Any], expected_terms: List[str], k: int = 3) -> bool:
    """Return True if all expected terms appear somewhere across top-k chunks combined."""
    if not expected_terms:
        return False
    haystack_parts: List[str] = []
    for item in (resp.get("results") or [])[:k]:
        haystack_parts.append(str(item.get("chunk_text") or ""))
        haystack_parts.append(item_source_path(item))
    haystack = " ".join(haystack_parts).lower()
    return all(term.lower() in haystack for term in expected_terms)


def has_hit_at_k(
    resp: Dict[str, Any],
    expected_terms: List[str],
    k: int = 3,
    expected_source: Optional[str] = None,
    expected_chunk_id: Optional[Any] = None,
    expected_span: Optional[str] = None,
) -> bool:
    """Return True only if a single top-k chunk satisfies the reference criterion."""
    has_ref = bool(expected_terms or expected_chunk_id is not None or expected_span)
    if not has_ref and not expected_source:
        return False
    for item in (resp.get("results") or [])[:k]:
        if expected_source and not source_matches(item_source_path(item), expected_source):
            continue
        if expected_chunk_id is not None:
            if str(item.get("id")) == str(expected_chunk_id):
                return True
            continue
        text = str(item.get("chunk_text") or "").lower()
        if expected_span:
            if expected_span.lower() in text:
                return True
            continue
        if expected_terms and all(term.lower() in text for term in expected_terms):
            return True
    return False


def extract_semantic_score(item: Dict[str, Any]) -> float:
    raw = item.get("semantic_score")
    if raw is None and isinstance(item.get("scores"), dict):
        raw = item["scores"].get("semantic")
    if raw is None:
        raw = item.get("rerank_score")
    try:
        return float(raw) if raw is not None else 0.0
    except (TypeError, ValueError):
        return 0.0


def response_has_active_rerank(resp: Dict[str, Any]) -> bool:
    results = resp.get("results") or []
    return any(extract_semantic_score(item) > 0.0 for item in results)


def run_benchmark(
    api_url: str,
    api_key: str,
    queries: List[Dict[str, Any]],
    rounds: int = 1,
    warmup: bool = True,
    offline_wiring_only: bool = False,
) -> Dict[str, Any]:
    base = api_url.rstrip("/")
    if not base.endswith("/api/agent"):
        base = f"{base}/api/agent"
    num_rounds = max(1, rounds)

    if warmup and queries:
        sample = queries[0]
        for is_fast in (False, True):
            wbody: Dict[str, Any] = {"query": sample["query"], "limit": 3}
            if sample.get("project"):
                wbody["project"] = sample["project"]
            if is_fast:
                wbody["fast"] = True
            post_json(base, api_key, "/knowledge/search", wbody)

    mode_stats: Dict[str, Dict[str, Any]] = {
        mode: {
            "hits": 0,
            "pooled_hits": 0,
            "source_hits": 0,
            "source_total": 0,
            "latencies": [],
            "round_latencies": [[] for _ in range(num_rounds)],
            "bytes": [],
            "top3": {},
            "rerank_active": 0,
            "rerank_fallback": 0,
        }
        for mode in ("normal", "fast")
    }
    stale_decisions = 0
    decision_errors = 0

    for round_idx in range(num_rounds):
        for query_idx, item in enumerate(queries):
            qid = item["id"]
            query = item["query"]
            project = item.get("project")
            expected = item.get("expected_terms") or []
            exp_src = item.get("expected_source")
            exp_chunk_id = item.get("expected_chunk_id")
            exp_span = item.get("expected_span")

            order = (
                (("normal", False), ("fast", True))
                if (round_idx + query_idx) % 2 == 0
                else (("fast", True), ("normal", False))
            )
            for mode, is_fast in order:
                body: Dict[str, Any] = {"query": query, "limit": 3}
                if project:
                    body["project"] = project
                if is_fast:
                    body["fast"] = True
                _, data, ms, nbytes = post_json(base, api_key, "/knowledge/search", body)
                st = mode_stats[mode]
                if has_hit_at_k(
                    data,
                    expected,
                    k=3,
                    expected_source=exp_src,
                    expected_chunk_id=exp_chunk_id,
                    expected_span=exp_span,
                ):
                    st["hits"] += 1
                if has_pooled_term_coverage(data, expected, k=3):
                    st["pooled_hits"] += 1
                if exp_src:
                    st["source_total"] += 1
                    if has_expected_source_at_k(data, exp_src, k=3):
                        st["source_hits"] += 1
                if data.get("results"):
                    if response_has_active_rerank(data):
                        st["rerank_active"] += 1
                    else:
                        st["rerank_fallback"] += 1
                st["latencies"].append(ms)
                st["round_latencies"][round_idx].append(ms)
                st["bytes"].append(nbytes)
                if round_idx == 0:
                    st["top3"][qid] = extract_paths(data, k=3)

            if round_idx == 0:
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

    total_obs = max(len(queries) * num_rounds, 1)
    norm_fallback = mode_stats["normal"]["rerank_fallback"]
    summary: Dict[str, Any] = {
        "queries": len(queries),
        "rounds": num_rounds,
        "observations_per_mode": len(queries) * num_rounds,
        "warmup": warmup,
        "alternated_order": True,
        "offline_wiring_only": offline_wiring_only,
        "stale_decisions": stale_decisions,
        "decision_errors": decision_errors,
        "top3_overlap_avg": round(sum(overlaps) / len(overlaps), 3) if overlaps else 0.0,
        "rerank_fallback_flagged": norm_fallback > 0,
        "modes": {},
    }
    for mode in ("normal", "fast"):
        st = mode_stats[mode]
        lats = st["latencies"]
        szs = st["bytes"]
        mode_entry: Dict[str, Any] = {
            "hits_at_3": st["hits"],
            "hit_rate": round(st["hits"] / total_obs, 3),
            "pooled_term_hits_at_3": st["pooled_hits"],
            "pooled_term_rate": round(st["pooled_hits"] / total_obs, 3),
            "rerank_active_responses": st["rerank_active"],
            "rerank_fallback_responses": st["rerank_fallback"],
            "latency_p50_ms": percentile(lats, 50),
            "latency_p95_ms": percentile(lats, 95),
            "latency_max_ms": round(max(lats), 2) if lats else 0.0,
            "round_p50_ms": [percentile(rl, 50) for rl in st["round_latencies"]],
            "round_p95_ms": [percentile(rl, 95) for rl in st["round_latencies"]],
            "payload_bytes_avg": round(sum(szs) / len(szs), 1) if szs else 0.0,
            "payload_bytes_max": max(szs) if szs else 0,
        }
        if st["source_total"] > 0:
            mode_entry["expected_source_hits_at_3"] = st["source_hits"]
            mode_entry["expected_source_total"] = st["source_total"]
        summary["modes"][mode] = mode_entry
    return summary


class RecordingHTTPServer(http.server.ThreadingHTTPServer):
    def __init__(self, addr: Tuple[str, int], handler: type[http.server.BaseHTTPRequestHandler]):
        super().__init__(addr, handler)
        self.record_lock = threading.Lock()
        self.recorded_requests: List[Dict[str, Any]] = []

    def clear_requests(self) -> None:
        with self.record_lock:
            self.recorded_requests.clear()

    def get_requests(self) -> List[Dict[str, Any]]:
        with self.record_lock:
            return list(self.recorded_requests)


def start_stub_server(queries: List[Dict[str, Any]]) -> Tuple[RecordingHTTPServer, str]:
    by_query = {q["query"]: q for q in queries}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length else b"{}"
            body = json.loads(raw.decode("utf-8"))
            srv = self.server
            assert isinstance(srv, RecordingHTTPServer)
            with srv.record_lock:
                srv.recorded_requests.append(
                    {
                        "path": self.path,
                        "project": body.get("project"),
                        "limit": body.get("limit"),
                        "query": body.get("query"),
                        "topic": body.get("topic"),
                        "fast": bool(body.get("fast", False)),
                    }
                )
            if self.path == "/api/agent/knowledge/search":
                qtext = body.get("query", "")
                req_proj = body.get("project")
                raw_lim = body.get("limit", 3)
                lim = max(1, int(raw_lim)) if raw_lim is not None else 3
                spec = by_query.get(qtext, {})
                spec_proj = spec.get("project")
                if req_proj and spec_proj and req_proj != spec_proj:
                    results: List[Dict[str, Any]] = []
                else:
                    terms = " ".join(spec.get("expected_terms") or ["note"])
                    qid = spec.get("id", "q00")
                    is_fast = bool(body.get("fast", False))
                    if not is_fast:
                        time.sleep(0.008)
                    sem_score = 0.0 if is_fast else 0.85
                    results = [
                        {
                            "id": 1,
                            "chunk_text": f"Matched terms: {terms} for {qtext}",
                            "semantic_score": sem_score,
                            "document": {"source_path": f"docs/{qid}.md", "project": req_proj or spec_proj},
                        },
                        {
                            "id": 2,
                            "chunk_text": "Secondary supporting excerpt",
                            "semantic_score": 0.0 if is_fast else 0.42,
                            "document": {"source_path": f"docs/{qid}-alt.md", "project": req_proj or spec_proj},
                        },
                    ][:lim]
                resp: Dict[str, Any] = {"results": results, "total": len(results)}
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

    server = RecordingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}"


def check_restart_consistency(
    kurt_bin: str,
    api_url: Optional[str] = None,
    api_key: str = "test-dummy-key",
    capture_server: Optional[RecordingHTTPServer] = None,
) -> Dict[str, Any]:
    """Invoke `kurt` twice per command and verify identical captured HTTP routing tuples."""
    owns_server = capture_server is None
    if capture_server is None:
        capture_server, target_url = start_stub_server([])
    else:
        target_url = api_url or f"http://127.0.0.1:{capture_server.server_address[1]}"

    try:
        env = os.environ.copy()
        env["KURT_API_URL"] = target_url
        env["KURT_API_KEY"] = api_key
        env["KURT_CONFIG"] = "/nonexistent-kurt-bench.toml"
        env["KURT_PROJECT_ALIASES"] = json.dumps({"app": "App", "apple": "Apple"})

        samples = [
            (
                ["search", "apple notes", "--project", "app", "--limit", "4"],
                ("/api/agent/knowledge/search", "App", 4),
            ),
            (
                ["decisions", "apple print", "--project", "apple", "--limit", "5"],
                ("/api/agent/decisions", "Apple", 5),
            ),
        ]
        mismatches = 0
        observed_routes: List[Dict[str, Any]] = []
        for args, expected_tuple in samples:
            seen_tuples: List[Optional[Tuple[Any, Any, Any]]] = []
            for _ in range(2):
                capture_server.clear_requests()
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
                reqs = capture_server.get_requests()
                tup = (
                    (reqs[-1]["path"], reqs[-1]["project"], reqs[-1]["limit"])
                    if reqs
                    else None
                )
                seen_tuples.append(tup)
                observed_routes.append({"args": args, "captured": list(tup) if tup else None})
            if seen_tuples[0] != expected_tuple or seen_tuples[1] != expected_tuple:
                mismatches += 1
        return {
            "checked": True,
            "ok": mismatches == 0,
            "mismatches": mismatches,
            "routes": observed_routes,
        }
    finally:
        if owns_server:
            capture_server.shutdown()
            capture_server.server_close()


def render_markdown(report: Dict[str, Any]) -> str:
    tag = " [offline wiring only]" if report.get("offline_wiring_only") else ""
    obs = report.get("observations_per_mode", report["queries"])
    lines = [
        f"# Kurt Search Quality & Latency Benchmark ({report['queries']} queries x {report.get('rounds', 1)} rounds){tag}",
        "",
        "| Mode | Single-chunk@3 | Hit rate | Pooled@3 | Rerank active/fallback | p50 (ms) | p95 (ms) | Max (ms) | Avg bytes |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for mode in ("normal", "fast"):
        m = report["modes"][mode]
        lines.append(
            f"| {mode} | {m['hits_at_3']}/{obs} | {m['hit_rate']:.3f} | "
            f"{m['pooled_term_hits_at_3']}/{obs} | "
            f"{m['rerank_active_responses']}/{m['rerank_fallback_responses']} | "
            f"{m['latency_p50_ms']:.2f} | {m['latency_p95_ms']:.2f} | {m['latency_max_ms']:.2f} | "
            f"{m['payload_bytes_avg']:.1f} |"
        )
    lines.extend(
        [
            "",
            f"- Top-3 overlap (normal vs fast): `{report['top3_overlap_avg']:.3f}`",
            f"- Rerank fallback flagged (normal): `{report.get('rerank_fallback_flagged', False)}`",
            f"- Stale decisions observed: `{report['stale_decisions']}` (errors: `{report['decision_errors']}`)",
        ]
    )
    rc = report.get("restart_consistency")
    if rc and rc.get("checked"):
        lines.append(f"- Restart routing consistency: `ok={rc['ok']}` (mismatches: `{rc.get('mismatches', 'n/a')}`)")
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Evaluate Kurt normal vs fast=true search quality and p95 latency.")
    parser.add_argument("--api-url", default=os.environ.get("KURT_API_URL", ""))
    parser.add_argument("--api-key", default=os.environ.get("KURT_API_KEY", ""))
    parser.add_argument("--queries", default=str(Path(__file__).with_name("queries_20.json")))
    parser.add_argument("--rounds", type=int, default=0, help="Measurement rounds (default: 2 in --self-test, else 1).")
    parser.add_argument("--no-warmup", action="store_true", help="Skip unmeasured warm-up requests before timing.")
    parser.add_argument("--kurt-bin", default="")
    parser.add_argument("--json-out", default="")
    parser.add_argument("--self-test", action="store_true", help="Run offline wiring check against a loopback stub.")
    args = parser.parse_args()

    queries = json.loads(Path(args.queries).read_text(encoding="utf-8"))
    rounds = args.rounds if args.rounds > 0 else (2 if args.self_test else 1)
    server: Optional[RecordingHTTPServer] = None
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

        report = run_benchmark(
            api_url,
            api_key,
            queries,
            rounds=rounds,
            warmup=not args.no_warmup,
            offline_wiring_only=args.self_test,
        )
        if args.kurt_bin:
            report["restart_consistency"] = check_restart_consistency(
                args.kurt_bin,
                api_url,
                api_key,
                capture_server=server if args.self_test else None,
            )
        else:
            report["restart_consistency"] = {"checked": False}

        print(render_markdown(report))
        if args.json_out:
            Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        if args.self_test:
            expected_obs = len(queries) * rounds
            assert report["offline_wiring_only"] is True
            assert report["modes"]["normal"]["hits_at_3"] == expected_obs
            assert report["modes"]["fast"]["hits_at_3"] == expected_obs
            assert report["modes"]["normal"]["rerank_active_responses"] == expected_obs
            assert report["rerank_fallback_flagged"] is False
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
