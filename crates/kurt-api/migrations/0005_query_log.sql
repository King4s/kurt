-- =============================================================================
-- 0005_query_log.sql — query-log (Fase 4, feature 2).
--
-- Applied against a PostgreSQL database with pgvector (see migrations/README.md).
--
-- Fyldes fire-and-forget (tokio::spawn) fra POST /api/agent/query og
-- POST /api/agent/knowledge/search; insert-fejl logges kun og faelder ALDRIG
-- requesten. Formaal: raamateriale til curator/stats ("hvad spoerges der om,
-- og hvor godt rammer soegningen").
--
-- top_score er kun meningsfuld for endpoint='search' (topkandidatens
-- hybrid/RRF-score); for 'query' er den ALTID NULL (agent_query har intet
-- sammenligneligt scoretal — svaret er LLM-komponeret).
-- =============================================================================
SET max_parallel_maintenance_workers = 0;  -- safe with small /dev/shm containers

CREATE TABLE agent_knowledge.query_log (
    id           bigserial PRIMARY KEY,
    endpoint     text NOT NULL CHECK (endpoint IN ('query', 'search')),
    question     text NOT NULL CHECK (char_length(question) BETWEEN 1 AND 4000),
    project      text,                                   -- raa projektparameter ('' -> NULL)
    agent        text NOT NULL,                          -- 'key:'+digest[..12] (endpoints har intet agent-felt)
    result_count integer NOT NULL DEFAULT 0,
    top_score    double precision,                       -- KUN 'search'; NULL for 'query'
    duration_ms  integer,
    created_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX idx_query_log_created  ON agent_knowledge.query_log (created_at DESC);
CREATE INDEX idx_query_log_endpoint ON agent_knowledge.query_log (endpoint, created_at DESC);
