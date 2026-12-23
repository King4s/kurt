-- =============================================================================
-- 0007_brain_review_fixes.sql — fixes found by an independent review of 0006.
--
-- 1. Idempotency is scoped to the authenticated principal. A key is only unique for the
--    caller that used it, so two agents in the same project cannot replay each other's
--    receipts, and one agent cannot probe another's key space.
-- 2. Deleting a project cascades to its Brain rows. The one-scope CHECK makes
--    ON DELETE SET NULL impossible anyway (it would leave both scope columns NULL), so the
--    previous constraint made project deletion fail instead of doing what it advertised.
--
-- Additive and safe to re-run.
-- =============================================================================

ALTER TABLE agent_knowledge.brain_receipts
    ADD COLUMN IF NOT EXISTS principal text;

UPDATE agent_knowledge.brain_receipts
    SET principal = 'legacy'
    WHERE principal IS NULL;

ALTER TABLE agent_knowledge.brain_receipts
    ALTER COLUMN principal SET NOT NULL;

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'brain_receipts_pkey'
          AND conrelid = 'agent_knowledge.brain_receipts'::regclass
          AND pg_get_constraintdef(oid) = 'PRIMARY KEY (idempotency_key)'
    ) THEN
        ALTER TABLE agent_knowledge.brain_receipts DROP CONSTRAINT brain_receipts_pkey;
        ALTER TABLE agent_knowledge.brain_receipts
            ADD CONSTRAINT brain_receipts_pkey PRIMARY KEY (principal, idempotency_key);
    END IF;
END $$;

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'brain_items_project_id_fkey'
          AND conrelid = 'agent_knowledge.brain_items'::regclass
    ) THEN
        ALTER TABLE agent_knowledge.brain_items DROP CONSTRAINT brain_items_project_id_fkey;
    END IF;
    ALTER TABLE agent_knowledge.brain_items
        ADD CONSTRAINT brain_items_project_id_fkey
        FOREIGN KEY (project_id) REFERENCES public.agent_projects(id) ON DELETE CASCADE;
END $$;
