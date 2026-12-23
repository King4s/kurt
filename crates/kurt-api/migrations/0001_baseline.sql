-- =============================================================================
-- 0001_baseline.sql — Kurt API baseline schema
--
-- BASELINE schema for Kurt API (PostgreSQL 15+ with pgvector).
--
-- ADVARSEL: Denne migration er ALLEREDE applied i prod og stage.
-- Koer den IKKE mod en eksisterende database — kun mod en frisk/tom database.
-- Se migrations/README.md.
--
-- Objekter:
--   schema agent_knowledge:  documents, chunks (pgvector 1536-dim embeddings,
--                            tsvector fuldtekst; tsv populeres af app-koden,
--                            ingen trigger)
--   schema public:           agent_projects, agent_sessions,
--                            agent_project_live_status
--
-- Kraever pgvector-extension (typen public.vector og operator-klassen
-- public.vector_cosine_ops).
-- =============================================================================

CREATE EXTENSION IF NOT EXISTS vector;

-- =============================================================================
-- Schema: agent_knowledge (Kurt vidensbase — dokumenter + chunks)
-- =============================================================================

CREATE SCHEMA agent_knowledge;

CREATE TABLE agent_knowledge.documents (
    id bigint NOT NULL,
    source_path text NOT NULL,
    title text,
    category text DEFAULT 'general'::text NOT NULL,
    language text DEFAULT 'da'::text NOT NULL,
    tags jsonb DEFAULT '[]'::jsonb,
    content_hash text NOT NULL,
    char_count integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE SEQUENCE agent_knowledge.documents_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE agent_knowledge.documents_id_seq OWNED BY agent_knowledge.documents.id;

ALTER TABLE ONLY agent_knowledge.documents ALTER COLUMN id SET DEFAULT nextval('agent_knowledge.documents_id_seq'::regclass);

CREATE TABLE agent_knowledge.chunks (
    id bigint NOT NULL,
    doc_id bigint,
    chunk_index integer NOT NULL,
    heading_path text,
    chunk_text text NOT NULL,
    chunk_hash text NOT NULL,
    embedding public.vector(1536),
    tsv tsvector,
    char_count integer DEFAULT 0 NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE SEQUENCE agent_knowledge.chunks_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE agent_knowledge.chunks_id_seq OWNED BY agent_knowledge.chunks.id;

ALTER TABLE ONLY agent_knowledge.chunks ALTER COLUMN id SET DEFAULT nextval('agent_knowledge.chunks_id_seq'::regclass);

ALTER TABLE ONLY agent_knowledge.documents
    ADD CONSTRAINT documents_pkey PRIMARY KEY (id);

ALTER TABLE ONLY agent_knowledge.documents
    ADD CONSTRAINT documents_source_path_key UNIQUE (source_path);

ALTER TABLE ONLY agent_knowledge.chunks
    ADD CONSTRAINT chunks_pkey PRIMARY KEY (id);

ALTER TABLE ONLY agent_knowledge.chunks
    ADD CONSTRAINT chunks_chunk_hash_key UNIQUE (chunk_hash);

ALTER TABLE ONLY agent_knowledge.chunks
    ADD CONSTRAINT chunks_doc_id_fkey FOREIGN KEY (doc_id) REFERENCES agent_knowledge.documents(id) ON DELETE CASCADE;

CREATE INDEX idx_docs_category ON agent_knowledge.documents USING btree (category);

CREATE INDEX idx_docs_language ON agent_knowledge.documents USING btree (language);

CREATE INDEX idx_chunks_doc_id ON agent_knowledge.chunks USING btree (doc_id);

-- Fuldtekst-soegning (tsv populeres af app-koden ved insert/update — ingen trigger)
CREATE INDEX idx_chunks_tsv ON agent_knowledge.chunks USING gin (tsv);

-- Semantisk soegning (pgvector ivfflat, cosine)
CREATE INDEX idx_chunks_embedding ON agent_knowledge.chunks USING ivfflat (embedding public.vector_cosine_ops) WITH (lists='100');

-- =============================================================================
-- Schema: public (agent-projekter + sessioner + live-status)
-- =============================================================================

CREATE TABLE public.agent_projects (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    name text NOT NULL,
    description text,
    path text,
    tags text[] DEFAULT '{}'::text[],
    repo_url text,
    host text,
    created_at timestamp with time zone DEFAULT now(),
    updated_at timestamp with time zone DEFAULT now(),
    stack text,
    status text DEFAULT 'active'::text,
    notes text,
    reusable_modules text[] DEFAULT '{}'::text[],
    public_urls text[] DEFAULT '{}'::text[],
    last_commit date,
    remote_url text,
    last_crawled_at timestamp with time zone
);

ALTER TABLE ONLY public.agent_projects
    ADD CONSTRAINT agent_projects_pkey PRIMARY KEY (id);

CREATE TABLE public.agent_sessions (
    id text NOT NULL,
    project_id uuid,
    project_name text,
    tool_name text NOT NULL,
    started_at timestamp with time zone DEFAULT now(),
    ended_at timestamp with time zone,
    summary text,
    commit_sha text,
    commit_message text,
    files_changed integer,
    status text DEFAULT 'active'::text,
    CONSTRAINT agent_sessions_status_check CHECK ((status = ANY (ARRAY['active'::text, 'completed'::text, 'abandoned'::text])))
);

ALTER TABLE ONLY public.agent_sessions
    ADD CONSTRAINT agent_sessions_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.agent_sessions
    ADD CONSTRAINT agent_sessions_project_id_fkey FOREIGN KEY (project_id) REFERENCES public.agent_projects(id) ON DELETE SET NULL;

CREATE INDEX idx_sessions_project ON public.agent_sessions USING btree (project_id);

CREATE INDEX idx_sessions_started ON public.agent_sessions USING btree (started_at DESC);

CREATE INDEX idx_sessions_status ON public.agent_sessions USING btree (status);

CREATE TABLE public.agent_project_live_status (
    project_id uuid NOT NULL,
    project_name text NOT NULL,
    status text DEFAULT 'active'::text NOT NULL,
    phase text DEFAULT ''::text NOT NULL,
    summary text DEFAULT ''::text NOT NULL,
    current_task text DEFAULT ''::text NOT NULL,
    next_action text DEFAULT ''::text NOT NULL,
    blockers text DEFAULT ''::text NOT NULL,
    risk text DEFAULT ''::text NOT NULL,
    environment text DEFAULT ''::text NOT NULL,
    updated_by text DEFAULT ''::text NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

ALTER TABLE ONLY public.agent_project_live_status
    ADD CONSTRAINT agent_project_live_status_pkey PRIMARY KEY (project_id);

ALTER TABLE ONLY public.agent_project_live_status
    ADD CONSTRAINT agent_project_live_status_project_id_fkey FOREIGN KEY (project_id) REFERENCES public.agent_projects(id) ON DELETE CASCADE;

CREATE INDEX agent_project_live_status_updated_idx ON public.agent_project_live_status USING btree (updated_at DESC);
