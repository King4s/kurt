#!/usr/bin/env python3
"""Unit tests for benchmarks/eval_search_quality.py (stdlib unittest)."""

from __future__ import annotations

import http.server
import json
import sys
import threading
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import eval_search_quality as esq  # noqa: E402


class EvalSearchQualityTests(unittest.TestCase):
    def test_single_chunk_hit_rejects_cross_chunk_pooling(self) -> None:
        resp = {
            "results": [
                {"id": 1, "chunk_text": "grid 500 mm", "document": {"source_path": "a.md"}},
                {"id": 2, "chunk_text": "height 248 cm", "document": {"source_path": "b.md"}},
            ]
        }
        self.assertFalse(esq.has_hit_at_k(resp, ["grid", "248"]))
        self.assertTrue(esq.has_pooled_term_coverage(resp, ["grid", "248"]))

    def test_reference_source_span_and_chunk_id_matching(self) -> None:
        resp = {
            "results": [
                {"id": 10, "chunk_text": "intro paragraph", "document": {"source_path": "docs/guide.md"}},
                {"id": 11, "chunk_text": "snap grid 248 mm rule", "document": {"source_path": "docs/spec.md"}},
            ]
        }
        self.assertTrue(esq.has_hit_at_k(resp, [], expected_source="docs/spec.md", expected_chunk_id=11))
        self.assertFalse(esq.has_hit_at_k(resp, [], expected_source="docs/guide.md", expected_chunk_id=11))
        self.assertTrue(esq.has_hit_at_k(resp, [], expected_source="spec.md", expected_span="grid 248 mm"))
        self.assertFalse(esq.has_hit_at_k(resp, [], expected_source="docs/spec.md", expected_span="missing"))
        self.assertTrue(esq.has_expected_source_at_k(resp, "docs/spec.md"))

    def test_flags_rerank_fallback_when_normal_returns_zero_semantic_scores(self) -> None:
        class ZeroSemanticHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                _ = self.rfile.read(length) if length else b"{}"
                if self.path == "/api/agent/knowledge/search":
                    payload = {
                        "results": [
                            {
                                "id": 1,
                                "chunk_text": "alpha beta",
                                "semantic_score": 0.0,
                                "document": {"source_path": "docs/a.md"},
                            }
                        ]
                    }
                else:
                    payload = {"stale_count": 0}
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), ZeroSemanticHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            rep = esq.run_benchmark(
                f"http://127.0.0.1:{srv.server_address[1]}",
                "dummy",
                [{"id": "q1", "query": "alpha", "expected_terms": ["alpha", "beta"]}],
                rounds=1,
                warmup=False,
            )
            self.assertTrue(rep["rerank_fallback_flagged"])
            self.assertEqual(rep["modes"]["normal"]["rerank_active_responses"], 0)
            self.assertEqual(rep["modes"]["normal"]["rerank_fallback_responses"], 1)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_warmup_alternating_order_rounds_and_stub_project_limit(self) -> None:
        queries = [
            {"id": "q1", "query": "first query", "project": "ProjA", "expected_terms": ["foo", "bar"]},
            {"id": "q2", "query": "second query", "project": "ProjB", "expected_terms": ["baz"]},
        ]
        srv, url = esq.start_stub_server(queries)
        try:
            rep = esq.run_benchmark(url, "dummy", queries, rounds=2, warmup=True, offline_wiring_only=True)
            self.assertTrue(rep["offline_wiring_only"])
            self.assertEqual(rep["observations_per_mode"], 4)
            self.assertEqual(len(rep["modes"]["normal"]["round_p50_ms"]), 2)
            self.assertFalse(rep["rerank_fallback_flagged"])

            reqs = [r for r in srv.get_requests() if r["path"] == "/api/agent/knowledge/search"]
            # 2 warmup + 2 rounds * 2 queries * 2 modes = 10 requests
            self.assertEqual(len(reqs), 10)
            # Round 0 q0 starts with normal (fast=False); Round 0 q1 alternates to fast (fast=True)
            self.assertFalse(reqs[2]["fast"])
            self.assertTrue(reqs[3]["fast"])
            self.assertTrue(reqs[4]["fast"])
            self.assertFalse(reqs[5]["fast"])

            # Verify stub respects project filter and limit
            _, mismatch, _, _ = esq.post_json(url, "dummy", "/api/agent/knowledge/search", {"query": "first query", "project": "Wrong", "limit": 3})
            self.assertEqual(mismatch["results"], [])
            _, limited, _, _ = esq.post_json(url, "dummy", "/api/agent/knowledge/search", {"query": "first query", "project": "ProjA", "limit": 1})
            self.assertEqual(len(limited["results"]), 1)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_restart_consistency_checks_captured_request_routing(self) -> None:
        from unittest import mock

        srv, url = esq.start_stub_server([])
        try:
            def fake_run(cmd: list[str], env: dict[str, str], **_: object) -> mock.Mock:
                sub = cmd[1]
                aliases = json.loads(env["KURT_PROJECT_ALIASES"])
                proj = aliases.get(cmd[cmd.index("--project") + 1], cmd[cmd.index("--project") + 1])
                lim = int(cmd[cmd.index("--limit") + 1])
                if sub == "search":
                    esq.post_json(env["KURT_API_URL"], "dummy", "/api/agent/knowledge/search", {"query": cmd[2], "project": proj, "limit": lim})
                else:
                    esq.post_json(env["KURT_API_URL"], "dummy", "/api/agent/decisions", {"topic": cmd[2], "project": proj, "limit": lim})
                return mock.Mock(returncode=0, stdout="identical", stderr="")

            with mock.patch("subprocess.run", side_effect=fake_run):
                ok_res = esq.check_restart_consistency("kurt", url, "dummy", capture_server=srv)
            self.assertTrue(ok_res["ok"])
            self.assertEqual(ok_res["mismatches"], 0)
            self.assertEqual(ok_res["routes"][0]["captured"], ["/api/agent/knowledge/search", "App", 4])
            self.assertEqual(ok_res["routes"][2]["captured"], ["/api/agent/decisions", "Apple", 5])

            # Same stdout, WRONG project/limit -> must fail routing check!
            def bad_route_run(cmd: list[str], env: dict[str, str], **_: object) -> mock.Mock:
                esq.post_json(env["KURT_API_URL"], "dummy", "/api/agent/knowledge/search", {"query": "x", "project": "Wrong", "limit": 99})
                return mock.Mock(returncode=0, stdout="identical", stderr="")

            with mock.patch("subprocess.run", side_effect=bad_route_run):
                bad_res = esq.check_restart_consistency("kurt", url, "dummy", capture_server=srv)
            self.assertFalse(bad_res["ok"])
            self.assertEqual(bad_res["mismatches"], 2)
        finally:
            srv.shutdown()
            srv.server_close()


if __name__ == "__main__":
    unittest.main()
