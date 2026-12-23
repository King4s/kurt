-- =============================================================================
-- 0004_facts.sql — bi-temporal verified facts (Fase 3).
--
-- Applied against a PostgreSQL database with pgvector (see migrations/README.md).
--
-- Tabellen er tom ved oprettelse, saa HNSW bygges direkte her
-- (build-after-data-reglen fra 0003 er irrelevant ved 0 raekker).
--
-- Bi-temporal semantik:
--   (valid_from, invalidated_at]   = gyldighedsinterval i virkeligheden
--   (created_at, observed_at)      = transaktions-/verifikationstid;
--                                    observed_at ER "sidst verificeret" og
--                                    bumpes af noop-reconciliation (re-verify).
--
-- Justeringer ift. det oprindelige oplaeg:
--   (a) bigserial (matcher 0001-baselinens sequence-stil, ikke identity)
--   (b) valid_from DEFAULT now() — Postgres kan ikke defaulte til en anden
--       kolonne; app-koden saetter begge eksplicit hvis backdatering oenskes
--   (c) observe_count + created_at + CHECK-constraints tilfoejet
--   (d) partial HNSW paa aktive fakta: superseded/invaliderede fakta
--       forsvinder automatisk fra vektorsoegningen
-- =============================================================================
SET max_parallel_maintenance_workers = 0;  -- safe with small /dev/shm containers

CREATE TABLE agent_knowledge.facts (
    id               bigserial PRIMARY KEY,
    statement        text NOT NULL CHECK (char_length(statement) BETWEEN 1 AND 1000),
    subject          text CHECK (subject IS NULL OR char_length(subject) <= 200),
    project_id       uuid REFERENCES public.agent_projects(id) ON DELETE SET NULL,
    source_path      text,                     -- note der affoedte faktummet
    observed_at      timestamptz NOT NULL DEFAULT now(),  -- SIDSTE verifikation (bumpes af noop!)
    valid_from       timestamptz NOT NULL DEFAULT now(),  -- FOERSTE observation
    invalidated_at   timestamptz,
    superseded_by    bigint REFERENCES agent_knowledge.facts(id),
    verified_against text NOT NULL DEFAULT 'manual',      -- '<kind>[:detalje]', kind ∈ file|container|db|api|manual
    confidence       real CHECK (confidence IS NULL OR (confidence >= 0 AND confidence <= 1)),
    observe_count    integer NOT NULL DEFAULT 1,          -- antal (re)verifikationer
    embedding        public.vector(384),                  -- passage-embedding (e5, "passage: "-praefiks)
    created_by       text NOT NULL,                       -- agent-navn fra kaldet, ellers 'key:'+digest[..12]
    created_at       timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX idx_facts_active   ON agent_knowledge.facts (observed_at DESC) WHERE invalidated_at IS NULL;
CREATE INDEX idx_facts_subject  ON agent_knowledge.facts (subject) WHERE invalidated_at IS NULL;
CREATE INDEX idx_facts_project  ON agent_knowledge.facts (project_id) WHERE invalidated_at IS NULL;
CREATE INDEX idx_facts_embedding_hnsw ON agent_knowledge.facts
  USING hnsw (embedding public.vector_cosine_ops) WITH (m = 16, ef_construction = 64)
  WHERE invalidated_at IS NULL;   -- partial: kun aktive fakta soeges
