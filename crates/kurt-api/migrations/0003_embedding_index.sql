-- 0003: HNSW index for chunk embeddings (pgvector >= 0.8 — supports iterative
-- index scans, which matters because search filters by scope prefixes).
--
-- Run ONLY AFTER the embedding backfill has completed (the embed-backfill
-- endpoint issues exactly this statement itself when remaining=0, so in the
-- normal flow this file is a no-op record). Building after data is loaded is
-- much faster than maintaining the index during the backfill.
--
-- Query-side session settings used by hybrid search:
--   SET LOCAL hnsw.ef_search = 100;
--   SET LOCAL hnsw.iterative_scan = relaxed_order;

CREATE INDEX IF NOT EXISTS idx_chunks_embedding_hnsw
  ON agent_knowledge.chunks USING hnsw (embedding public.vector_cosine_ops)
  WITH (m = 16, ef_construction = 64);
