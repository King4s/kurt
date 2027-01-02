# Changelog

## v0.4.1 — 2027-01-02

### Changed
- **Standalone local `kurt ui` Command Deck (`crates/kurt-client/src/ui_server.rs`):** Moved the obsidian/cyan SVG HUD out of `kurt-api` into `kurt-client` so `kurt ui [--port 3118] [--no-open]` launches a self-contained loopback-only desktop console with zero login prompt and zero API key exposed to the browser. `kurt-api` remains a pure headless API server.

## v0.4.0 — 2027-01-02

### Added
- **Standalone Sci-Fi HUD Command Deck (`/ui`):** Zero-dependency obsidian & glowing cyan HUD embedded directly into `kurt-api` (`crates/kurt-api/src/ui.rs` + `ui/{index.html,hud.css,charts.js,app.js}`). Features an animated AI core radar emblem, 4 multi-ring radial gauges, 14-day layered area throughput chart, latency/volume bar histograms, horizontal project coverage bars, segmented corpus pie, and an accessible 5-tab Operations Deck (`TRIAGE`, `DECISIONS`, `CANDIDATES`, `SEARCH`, `FEED`) with 1-click Verify/Retract, Reconcile, Digest, and Promote/Reject.
- **Live telemetry endpoint (`GET /api/agent/telemetry`):** Returns corpus stats, facts/stale breakdowns, `brain_items` summary, embedding cache hit/miss counters, auto-ingest status, Fang-Blood VC metadata, 14-day `query_log` daily buckets (avg + p95 ms), and latest 25 logged queries.
- **Embedding cache telemetry (`embed.rs`):** Atomic `QUERY_CACHE_HITS` / `QUERY_CACHE_MISSES` counters exposed via `query_cache_stats()`.
- **Self-learning digest (`POST /api/agent/digest`, `kurt digest`, `kurt_digest` MCP tool):** Extracts concise durable technical fact candidates from session summaries, PR notes, or diffs and captures them idempotently into `agent_knowledge.brain_items` (`status='candidate'`). Also runs best-effort on `POST /api/agent/sessions/end` when `summary` is >= 40 chars (disable with `"auto_digest": false`).
- **Candidate review inbox (`POST /api/agent/brain/candidates|promote|reject`):** Admin endpoints to list, promote (via `observe_fact`), or reject self-learned `brain_items` candidates.
- **13 MCP tools (`kurt-client`):** Added `kurt_digest` alongside the existing 12 tools.

## v0.3.0 — 2027-01-02

### Added
- **Query-embedding LRU/TTL cache (`crates/kurt-api/src/embed.rs`):** Bounded 256-entry, 5-minute TTL cache with double-checked locking inside the ONNX mutex so repeated queries and concurrent hook requests sharing the same query string only run ONNX inference once.
- **Sargable scope filtering & project cache (`scope.rs`, `knowledge.rs`, `main.rs`, `agent2.rs`):** Replaced per-row `EXISTS (SELECT 1 FROM unnest(...) WHERE left(lower(...)))` with a `MATERIALIZED scoped_docs` CTE using `lower(d.source_path) = ANY(...) OR lower(d.source_path) LIKE ANY(...)`, plus a 60s cached `agent_projects` loader invalidated on project upsert.
- **Document deduplication (`dedup_by_doc: true`):** Added optional `dedup_by_doc` flag to `POST /api/agent/knowledge/search`, `--dedup` flag on `kurt search`, and `dedup_by_doc` on `kurt_search` MCP tool.
- **Orphan document pruning (`crates/kurt-api/src/ingest_prune.rs`):** Auto-ingest and manual ingest now prune DB documents missing from disk under verified ingest roots, protected by root-existence check, `KURT_PRUNE_MAX_DOCS` (default `500`), and >25% ratio safety guard (`force_prune=true` overrides).
- **Explicit fact lifecycle endpoints (`facts/lifecycle.rs`):** Added admin-only `POST /api/agent/facts/:id/retract` and `POST /api/agent/facts/:id/verify` (with journal entries) plus `kurt retract`/`kurt verify` CLI commands and `kurt_retract`/`kurt_verify` MCP tools.
- **Retryable observation reconciliation (`facts/reconcile.rs`):** Queues retryable failed-open observations and exposes admin-only `POST /api/agent/observe/reconcile-pending`, `kurt reconcile`, and `kurt_reconcile` MCP tool (supports `dry_run`, explicit `fact_ids`, and duplicate-subject scanning).
- **Staleness & duplicate-subject audit (`facts/audit.rs`):** Added `POST /api/agent/facts/audit`, `kurt audit`, and `kurt_audit` MCP tool reporting active/stale/missing-embedding counts, stale totals by project, oldest stale facts, and duplicate active subjects.
- **Unified Brain + Facts recall (`brain_facts.rs`, `brain.rs`):** `POST /api/agent/brain/recall` now optionally merges scope-filtered active facts (default `include_facts: true`) into `kurt-brain-core` ranking and budgeting.
- **Versioned decision hook (`kurt-client/src/hook.rs`):** `kurt hook-context` now injects compact `/api/agent/decisions` briefs (`vN`, date, `[stale]`, `[replaces #id]`), shares the exact query string with `/knowledge/search` (`dedup_by_doc: true`, `fast: true`), and gates `/brain/recall` behind `KURT_HOOK_INCLUDE_BRAIN=1`.
- **12 MCP tools (`kurt-client`):** Expanded stdio MCP server from 8 to 12 tools (`kurt_retract`, `kurt_verify`, `kurt_reconcile`, `kurt_audit`).
- **Fang-Blood CI bundle verification (`scripts/verify_fang_bundle.py`, `.github/workflows/ci.yml`):** Verifies `fang/kurt.bundle-cert.json` schema, exact kernel coverage, SHA-256 digests, proof counts, and invokes `fang-blood cert-bundle --verify` when installed.

### Changed
- Extracted `crates/kurt-api/src/deepseek.rs` from `main.rs` so every source file remains well under 750 lines.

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
