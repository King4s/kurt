-- 0002: switch chunk embeddings to 384 dims (intfloat/multilingual-e5-small,
-- cosine). The old vector(1536) column (OpenAI dims) was never populated —
-- fully NULL in prod and stage — so the type change is instant and lossless.
--
-- The old ivfflat index is dropped here. The replacement HNSW index is
-- deliberately NOT created in this migration: it is built AFTER the embedding
-- backfill (build-after-data is fastest; the embed-backfill endpoint issues it
-- itself once remaining=0). For the record, the statement is:
--
--   CREATE INDEX IF NOT EXISTS idx_chunks_embedding_hnsw
--     ON agent_knowledge.chunks USING hnsw (embedding public.vector_cosine_ops)
--     WITH (m = 16, ef_construction = 64);
--
-- (also kept as migrations/0003_embedding_index.sql — run that one only after
-- the backfill has completed, or let the endpoint do it.)

DROP INDEX IF EXISTS agent_knowledge.idx_chunks_embedding;
ALTER TABLE agent_knowledge.chunks ALTER COLUMN embedding TYPE public.vector(384);
