# Kurt

**Kurt** is a Second Brain and formally verified knowledge engine for AI agents.

It combines hybrid Markdown RAG (`pgvector` + full-text search), a bi-temporal verified Fact Store, access-scoped shared agent memory, a unified CLI & stdio MCP server, and a concurrent fail-open pre-LLM shell hook — with security- and policy-critical logic mathematically proved in [Fang](https://github.com/King4s/fang).

## Architecture

```text
crates/
  kurt-brain-core/   Pure domain rules (scope isolation, idempotency, supersession, bounded recall)
  kurt-api/          Rust/Axum HTTP API, PostgreSQL + pgvector, local ONNX embeddings, guarded read-only live SQL
  kurt-client/       Standalone `kurt` binary: CLI, stdio MCP server (13 tools), and concurrent `hook-context`
fang/                5 formally verified `#[total]` Fang kernels + SHA-256 proof certificates
skill/               Agent-agnostic `SKILL.md` for using Kurt via MCP or CLI
```

## Formally Verified Fang Kernels (`362/362` VCs)

Every kernel in `fang/` consists of `#[total]` functions proved overflow-free and ReDoS-free with `fang 2026.12.29+1123`:

| Module | VCs | Purpose |
| --- | ---: | --- |
| `fang/kurt_brain_kernel.fg` | 72 | Owner-only private scope isolation, capture validation, verified status promotion, idempotency keys, optimistic supersession, bounded recall, overflow-safe exponential backoff |
| `fang/kurt_gate.fg` | 98 | Bounded case-insensitive substring and whole-term alias matching, deterministic pre-LLM recall gate, context budget clamp, fact freshness bucketing |
| `fang/kurt_sql_guard.fg` | 139 | Read-only SQL validator (blocks mutations, multi-statements, and `security definer` at any offset), `LIMIT` detection, row-limit clamping |
| `fang/kurt_path_scope.fg` | 47 | Relative note path validator (blocks absolute paths, `..` traversal, control chars, backslashes) and segment-boundary scope prefix matching |
| `fang/kurt_transport_policy.fg` | 6 | HTTP status classification, retryability, and outbox-blocking policy (for Rust/Python clients) |

Re-verify and check certificates locally with [Fang-Blood](https://github.com/King4s/fang-blood) (or standalone `fang`):

```bash
fang-blood cert-bundle fang -o fang/kurt.bundle-cert.json
fang-blood cert-bundle --verify fang/kurt.bundle-cert.json
```

## Quickstart

### Option A: Docker Compose (`pgvector` + `kurt-api`)

```bash
export POSTGRES_PASSWORD="replace-with-strong-password"
export AGENT_ADMIN_API_KEYS="replace-with-admin-key"
export AGENT_API_KEYS="replace-with-scoped-key"
docker compose up --build -d
curl -sf http://127.0.0.1:3115/api/agent/health
```

Migrations in `crates/kurt-api/migrations/` run automatically on first database initialization.

### Option B: Run Manually

#### 1. Database (PostgreSQL 15+ with `pgvector`)

Apply migrations in `crates/kurt-api/migrations/` in order against a fresh database:

```bash
for f in crates/kurt-api/migrations/*.sql; do
  psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f "$f"
done
```

### 2. Run `kurt-api`

Copy `crates/kurt-api/.env.example` to `.env`, set `DATABASE_URL` and API keys, then:

```bash
cargo run --release -p kurt-api
```

Key endpoints:
- `GET  /ui` (standalone zero-dependency Sci-Fi HUD Command Deck)
- `GET  /api/agent/telemetry` (corpus, facts, cache hit rate, 14-day query latency & recent feed)
- `POST /api/agent/digest` (self-learning candidate extraction into `brain_items`)
- `POST /api/agent/brain/candidates` | `/promote` | `/reject` (admin candidate review inbox)
- `GET  /api/agent/health`
- `GET  /api/agent/projects`
- `POST /api/agent/query`
- `POST /api/agent/knowledge/search` (supports `"fast": true` and `"dedup_by_doc": true`)
- `POST /api/agent/write`
- `POST /api/agent/observe` (returns `persisted`, `reconciliation_skip_reason`, `reconciliation_retryable` alongside `action`/`id`/`superseded`/`reconciliation`)
- `POST /api/agent/observe/reconcile-pending` (replay reconciliation for failed-open observations and duplicate subjects)
- `POST /api/agent/facts` (supports optional `"stale_only": true` for oldest-first stale review)
- `POST /api/agent/facts/audit` (stale counts by project, oldest stale facts, and duplicate active subjects)
- `POST /api/agent/facts/:id/retract` (invalidate a fact with optional reason / `superseded_by`)
- `POST /api/agent/facts/:id/verify` (re-verify an active fact by ID)
- `POST /api/agent/decisions` (compact task decision brief with `version`, `source`, `observed_at`, `stale`, `supersedes`, and `brief_markdown`)
- `POST /api/agent/brain/capture`
- `POST /api/agent/brain/recall` (merges scoped active facts when `include_facts` is true, default `true`)
- `POST /api/agent/brain/receipt`
- `POST /api/agent/forge-hook` (HMAC-SHA256 verified Forgejo/Gitea webhook)

### 3. Configure & use `kurt` (`kurt-client`)

Build:

```bash
cargo build --release -p kurt-client
```

Configure via environment variables or `~/.config/kurt/kurt.toml` (override path with `KURT_CONFIG`):

```toml
api_url = "http://127.0.0.1:3115/api/agent"
api_key = "REPLACE_WITH_YOUR_KEY"

[aliases]
app = "My App"
```

Run as CLI, MCP server, or pre-LLM hook:

```bash
kurt health
kurt query "how does auth deploy?" --project app
kurt observe --statement "Primary DB is Postgres 16" --subject infra/db/primary --verified_against container:postgres
kurt decisions "print colors" --project my-app --format md
kurt audit --stale-days 30
kurt digest --text "Switched Postgres shared_buffers to 1GB." --project my-app --dry-run
kurt reconcile --dry-run
kurt retract 42 --reason "obsolete" --superseded-by 99
kurt verify 99 --verified-against api:health
kurt mcp serve
kurt hook-context < hook_payload.json
```

### Pre-LLM Hook Environment Variables

- `KURT_HOOK_SKIP_PROFILES`: comma-separated profile names to skip
- `KURT_HOOK_DEFAULT_PROJECT`: fallback project name when no alias matches the message
- `KURT_HOOK_PROFILE_PROJECTS`: JSON map `{"profile": "Project Name"}`
- `KURT_PROJECT_ALIASES`: JSON map `{"alias": "Canonical Project Name"}`
- `KURT_HOOK_TIMEOUT_MS`: per-lookup timeout in ms (default `1500`, clamped `100..=10000`)
- `KURT_HOOK_COOLDOWN_SECS`: cooldown between full search injections in seconds (default `90`, clamped `0..=3600`)
- `KURT_HOOK_BUDGET`: max injected context chars (default `2200`, clamped via Fang `clamp_context_budget` to `256..=4000`)

## Tests & Benchmarks

```bash
cargo test --workspace --locked
python3 benchmarks/eval_search_quality.py --self-test --kurt-bin target/debug/kurt
```

Run the 20-query quality & p95 latency benchmark (`normal` vs `fast=true`) against a live Kurt instance:

```bash
python3 benchmarks/eval_search_quality.py --api-url http://127.0.0.1:3115 --api-key "$KURT_API_KEY" --kurt-bin target/release/kurt
```

## License

Apache-2.0 — see [LICENSE](LICENSE).
