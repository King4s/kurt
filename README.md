# Kurt

**Kurt** is a Second Brain and formally verified knowledge engine for AI agents.

It combines hybrid Markdown RAG (`pgvector` + full-text search), a bi-temporal verified Fact Store, access-scoped shared agent memory, a unified CLI & stdio MCP server, and a concurrent fail-open pre-LLM shell hook — with security- and policy-critical logic mathematically proved in [Fang](https://github.com/King4s/fang).

## Architecture

```text
crates/
  kurt-brain-core/   Pure domain rules (scope isolation, idempotency, supersession, bounded recall)
  kurt-api/          Rust/Axum HTTP API, PostgreSQL + pgvector, local ONNX embeddings, guarded read-only live SQL
  kurt-client/       Standalone `kurt` binary: CLI, stdio MCP server (7 tools), and concurrent `hook-context`
fang/                5 formally verified `#[total]` Fang kernels + SHA-256 proof certificates
skill/               Agent-agnostic `SKILL.md` for using Kurt via MCP or CLI
```

## Formally Verified Fang Kernels (`336/336` VCs)

Every kernel in `fang/` consists of `#[total]` functions proved overflow-free and ReDoS-free with `fang 2026.12.23+2144`:

| Module | VCs | Purpose |
| --- | ---: | --- |
| `fang/kurt_brain_kernel.fg` | 72 | Owner-only private scope isolation, capture validation, verified status promotion, idempotency keys, optimistic supersession, bounded recall, overflow-safe exponential backoff |
| `fang/kurt_gate.fg` | 72 | Bounded case-insensitive hint matching, deterministic pre-LLM recall gate, context budget clamp, fact freshness bucketing |
| `fang/kurt_sql_guard.fg` | 139 | Read-only SQL validator (blocks mutations, multi-statements, and `security definer` at any offset), `LIMIT` detection, row-limit clamping |
| `fang/kurt_path_scope.fg` | 47 | Relative note path validator (blocks absolute paths, `..` traversal, control chars, backslashes) and segment-boundary scope prefix matching |
| `fang/kurt_transport_policy.fg` | 6 | HTTP status classification, retryability, and outbox-blocking policy (for Rust/Python clients) |

Re-verify and check certificates locally:

```bash
for m in kurt_brain_kernel kurt_gate kurt_sql_guard kurt_path_scope kurt_transport_policy; do
  fang check "fang/${m}.fg" --cache --format json
  fang cert --verify "fang/${m}.cert.json"
done
```

## Quickstart

### 1. Database (PostgreSQL 15+ with `pgvector`)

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
- `GET  /api/agent/health`
- `GET  /api/agent/projects`
- `POST /api/agent/query`
- `POST /api/agent/knowledge/search`
- `POST /api/agent/write`
- `POST /api/agent/observe`
- `POST /api/agent/facts`
- `POST /api/agent/brain/capture`
- `POST /api/agent/brain/recall`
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
kurt mcp serve
kurt hook-context < hook_payload.json
```

### Pre-LLM Hook Environment Variables

- `KURT_HOOK_SKIP_PROFILES`: comma-separated profile names to skip
- `KURT_HOOK_DEFAULT_PROJECT`: fallback project name when no alias matches the message
- `KURT_HOOK_PROFILE_PROJECTS`: JSON map `{"profile": "Project Name"}`
- `KURT_PROJECT_ALIASES`: JSON map `{"alias": "Canonical Project Name"}`

## Tests

```bash
cargo test --workspace
```

## License

Apache-2.0 — see [LICENSE](LICENSE).
