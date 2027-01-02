# Changelog

## v0.2.1 — 2027-01-02

### Added
- **Bounded Postgres startup retry (`crates/kurt-api/src/db.rs`):** Retries Postgres connection up to 15 times with bounded 1–4s backoff so container reboot DNS races no longer crash-loop `kurt-api`.
- **`stale_only` filter (`POST /api/agent/facts`):** Returns only active facts older than 30 days, ordered oldest-first when no `query` is provided.
- **Persistent hook state directory (`kurt-client/src/hook.rs`):** Uses `$XDG_STATE_HOME/kurt-hook` (or `~/.local/state/kurt-hook` on Unix / `%LOCALAPPDATA%\kurt-hook` on Windows) before falling back to `$TMPDIR/kurt-hook-state-<user>`, so hook cooldowns and metrics survive reboots.
- **Fang-Blood bundle certificate (`fang/kurt.bundle-cert.json`):** Verified all 5 kernels (`362/362` VCs) with `fang-blood 1.0.0` Merkle-root proof bundle.

### Fixed
- Strict benchmark scoring, rerank fallback detection, and request-level routing check (`347e0e8`, Issue #2).

## v0.2.0 — 2026-12-30

First tagged public release of Kurt, addressing every finding and follow-up suggestion from external evaluation (`#1` and the 2026-12-30 field report).

### Added
- **Explicit `observe` fail-open diagnostics (`POST /api/agent/observe`):** Added `persisted` (`true`), `reconciliation_skip_reason` (`null` or typed cause such as `no_embedding_or_subject`, `no_candidates`, `candidate_lookup_error`, `llm_unconfigured`, `llm_timeout`, `llm_transport_error`, `llm_http_error`, `llm_invalid_json`, `llm_invalid_decision`, `concurrent_invalidation`), and `reconciliation_retryable` (`bool`) alongside all existing fields.
- **Compact task decision brief (`POST /api/agent/decisions`, `kurt decisions`, `kurt_decisions` MCP tool):** Returns active (or superseded) decisions matching a topic/project with `version` lineage depth, `observed_at` date, `source_path` / `verified_against`, `stale` flag, directly `supersedes` references, and a ready-to-inject `brief_markdown`.
- **Reproducible 20-query quality & p95 benchmark harness (`benchmarks/queries_20.json`, `benchmarks/eval_search_quality.py`):** Compares normal vs `fast=true` search across hits@3, top-3 overlap, stale decision count, payload size, p50/p95/max latency, and client restart routing consistency (with offline `--self-test` mode).
- **Fast hybrid hook search (`fast=true`):** `POST /api/agent/knowledge/search` accepts `"fast": true` to keep full hybrid RRF while skipping the external LLM reranker; `kurt hook-context` sends `"fast": true` with default timeout `1500 ms`.
- **GitHub Releases workflow (`.github/workflows/release.yml`):** Publishes signed SHA-256 `kurt` CLI/MCP binaries for Linux x64, Windows x64, macOS x64, and macOS arm64 on every `v*` tag.

### Fixed
- **Deterministic whole-term alias matching (`fang/kurt_gate.fg`, `alias.rs`):** Replaced ambiguous substring matching with Fang-proved `contains_whole_term_ci` and cached alias loading.
- **Projectless search routing (`kurt search`, `kurt_search`):** Preserves `limit` up to `50` and calls `/api/agent/knowledge/search` instead of falling back to `/api/agent/query`.
- **Session alias normalization (`kurt session start`):** Normalizes project aliases consistently before posting.
- **MCP JSON parse errors:** Malformed JSON input returns standard JSON-RPC `-32700 Parse error` and keeps the stdio stream alive.
- **API health check:** `GET /api/agent/health` performs a bounded 2s `SELECT 1` DB probe (`200` / `503`).
- **Search pagination bounds:** Clamps `limit` (`1..=50`), `offset` (`0..=200`), and SQL candidate window (`50..=250`).
