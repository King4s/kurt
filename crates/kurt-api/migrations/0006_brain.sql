-- =============================================================================
-- 0006_brain.sql — Kurt Brain: shared, access-scoped project memory.
--
-- Additive. `agent_knowledge.facts` (0004) stays as it is: facts are claims Kurt
-- already curates with an LLM reconciliation loop. Brain rows are *captured
-- statements with provenance* — a candidate until a server-side check promotes
-- it, and never writable outside the caller's project scope.
--
-- Scope is exactly one of:
--   project_id NOT NULL  -> visible to principals granted that project
--   private_owner NOT NULL -> visible only to that principal
-- The CHECK makes "both" and "neither" unrepresentable.
--
-- Receipts make capture idempotent: the same key with the same payload replays
-- the original result; the same key with a different payload is a conflict.
-- =============================================================================

CREATE SCHEMA IF NOT EXISTS agent_knowledge;

CREATE TABLE IF NOT EXISTS agent_knowledge.brain_items (
    id             bigserial PRIMARY KEY,
    claim          text NOT NULL CHECK (char_length(claim) BETWEEN 1 AND 2000),
    kind           text NOT NULL CHECK (kind IN ('user_decision', 'observed_fact', 'proposal')),
    status         text NOT NULL CHECK (status IN ('candidate', 'verified', 'stale', 'superseded', 'rejected')),
    project_id     uuid REFERENCES public.agent_projects(id) ON DELETE SET NULL,
    private_owner  text CHECK (private_owner IS NULL OR char_length(private_owner) BETWEEN 1 AND 200),
    evidence_ref   text CHECK (evidence_ref IS NULL OR char_length(evidence_ref) <= 512),
    source_ref     text CHECK (source_ref IS NULL OR char_length(source_ref) <= 512),
    version        integer NOT NULL DEFAULT 1 CHECK (version >= 1),
    supersedes_id  bigint REFERENCES agent_knowledge.brain_items(id) ON DELETE SET NULL,
    observed_at    timestamptz NOT NULL DEFAULT now(),
    created_by     text NOT NULL,
    created_at     timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT brain_items_one_scope CHECK ((project_id IS NULL) <> (private_owner IS NULL))
);

-- Recall filters on status + scope before it ranks; both are covered here.
CREATE INDEX IF NOT EXISTS idx_brain_items_scope_project
    ON agent_knowledge.brain_items (project_id, status, observed_at DESC)
    WHERE project_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_brain_items_scope_private
    ON agent_knowledge.brain_items (private_owner, status, observed_at DESC)
    WHERE private_owner IS NOT NULL;

CREATE TABLE IF NOT EXISTS agent_knowledge.brain_receipts (
    idempotency_key text PRIMARY KEY CHECK (char_length(idempotency_key) BETWEEN 1 AND 200),
    fingerprint     text NOT NULL,
    state           text NOT NULL CHECK (state IN ('pending', 'applied', 'conflicted', 'rejected')),
    item_id         bigint REFERENCES agent_knowledge.brain_items(id) ON DELETE SET NULL,
    version         integer NOT NULL DEFAULT 1,
    created_at      timestamptz NOT NULL DEFAULT now()
);

-- Receipt lookup by item for read-back after a lost response.
CREATE INDEX IF NOT EXISTS idx_brain_receipts_item
    ON agent_knowledge.brain_receipts (item_id)
    WHERE item_id IS NOT NULL;
