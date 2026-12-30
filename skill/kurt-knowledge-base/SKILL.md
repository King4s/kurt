---
name: kurt-knowledge-base
description: Use BEFORE grepping code or inspecting live infrastructure to query Kurt's project knowledge base, verified fact store, and shared agent memory — and whenever recording verified facts, architecture decisions, or deployment outcomes after completing work.
---

# Kurt Knowledge Base Skill

Kurt is a project knowledge base combining:

- **Hybrid RAG search** (PostgreSQL `pgvector` + full-text search) over Markdown documentation
- **Bi-temporal verified Fact Store** (`POST /api/agent/observe`, `POST /api/agent/facts`) with staleness detection (`> 30 days`) and contradiction supersession
- **Scoped Agent Memory** (`POST /api/agent/brain/capture`, `/recall`, `/receipt`) with owner-only private scope and idempotent replay

## Via MCP (`kurt mcp serve`)

Available tools (8):

| Tool | Purpose |
| --- | --- |
| `kurt_query` | Ask a question and get a composed answer with cited sources (`project` optional) |
| `kurt_search` | Fast hybrid chunk search (`project` optional; infers project from configured aliases) |
| `kurt_facts` | Query or list verified facts by `subject`, `project`, or semantic `query` |
| `kurt_decisions` | Build a compact task decision brief with source, date, version lineage, stale flag, and superseded refs |
| `kurt_observe` | Record ONE concrete, currently-true fact with `subject` slug and `verified_against` (`file`, `container`, `db`, `api`, `manual`) |
| `kurt_write` | Write a Markdown note (body only, no frontmatter) under a registered project path |
| `kurt_projects` | List known projects and stats |
| `kurt_health` | Check API reachability |

## Via CLI

```bash
kurt health
kurt projects
kurt query "how does auth deploy?" --project my-app
kurt search "postgres backup" --project my-app --limit 10
kurt facts --subject infra/db --limit 20
kurt decisions "print colors" --project my-app --format md
kurt observe --statement "Primary Postgres runs version 16" --subject infra/db/primary --verified_against container:postgres --agent my-agent
kurt write --path my-app/docs/2026-01-15-decision.md --project my-app --description "Auth decision" < body.md
```

## Working Rules

1. **Query before grepping**: Code shows *what* exists; Kurt records *why* decisions were made and current verified facts.
2. **State how you verified**: Pass `--verified_against file:<path> | container:<name> | db:<name> | api:<url> | manual`.
3. **Never write secrets**: Do not store API keys, tokens, passwords, or private credentials in notes or facts.
4. **Keep facts atomic and dated**: Use one fact per `kurt_observe` call with a stable slug (e.g. `infra/db/primary`).
