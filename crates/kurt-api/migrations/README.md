# kurt-api Migrations

Apply these SQL migrations in order to a fresh PostgreSQL 15+ database with the `pgvector` extension enabled:

1. `0001_baseline.sql` — Creates schema `agent_knowledge` (`documents`, `chunks`) and `public` (`agent_projects`, `agent_sessions`, `agent_project_live_status`).
2. `0002_embedding_dim.sql` — Updates `agent_knowledge.chunks.embedding` to `vector(384)` for `intfloat/multilingual-e5-small`.
3. `0003_embedding_index.sql` — Creates the HNSW cosine index on `chunks.embedding` (run after initial backfill).
4. `0004_facts.sql` — Adds bi-temporal `agent_knowledge.facts` with partial HNSW index.
5. `0005_query_log.sql` — Adds `agent_knowledge.query_log` for search/query telemetry.
6. `0006_brain.sql` — Adds Kurt Brain memory items and idempotency receipts.
7. `0007_brain_review_fixes.sql` — Adds hardening constraints for Kurt Brain.

Example:

```bash
for f in migrations/*.sql; do
  psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f "$f"
done
```
