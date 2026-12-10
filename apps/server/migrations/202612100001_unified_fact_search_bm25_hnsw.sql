-- Unified fact facet/topic metadata, high-dimensional halfvec HNSW indexes,
-- unified search projection (memory_search_docs), and inverted BM25 postings
-- (memory_search_postings). No per-topic physical table or collection sharding.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- 1. Soft multi-label topics and facet indexes on unified `facts` table.
ALTER TABLE facts
  ADD COLUMN IF NOT EXISTS topics TEXT[] NOT NULL DEFAULT '{}';

UPDATE facts
SET topics = ARRAY(
  SELECT DISTINCT LOWER(BTRIM(elem))
  FROM jsonb_array_elements_text(metadata->'topics') AS elem
  WHERE BTRIM(elem) <> ''
)
WHERE jsonb_typeof(metadata->'topics') = 'array'
  AND cardinality(topics) = 0;

CREATE INDEX IF NOT EXISTS idx_facts_scope_category
  ON facts (user_id, generation_id, LOWER(COALESCE(category, '')))
  WHERE COALESCE(category, '') <> '';

CREATE INDEX IF NOT EXISTS idx_facts_scope_subject
  ON facts (user_id, generation_id, LOWER(COALESCE(subject, '')))
  WHERE COALESCE(subject, '') <> '';

CREATE INDEX IF NOT EXISTS idx_facts_topics_gin
  ON facts USING gin (topics);

-- 2. Soft facet payload columns & high-dim halfvec HNSW indexes on `memory_embeddings`.
ALTER TABLE memory_embeddings
  ADD COLUMN IF NOT EXISTS category TEXT NOT NULL DEFAULT '',
  ADD COLUMN IF NOT EXISTS topics TEXT[] NOT NULL DEFAULT '{}';

UPDATE memory_embeddings e
SET
  category = LOWER(BTRIM(COALESCE(f.category, ''))),
  topics = COALESCE(f.topics, '{}'::TEXT[])
FROM facts f
WHERE e.user_id = f.user_id
  AND e.node_id = f.node_id
  AND e.node_type = 'fact'
  AND (e.category = '' AND cardinality(e.topics) = 0);

UPDATE memory_embeddings e
SET category = LOWER(BTRIM(COALESCE(k.category, '')))
FROM key_memories k
WHERE e.user_id = k.user_id
  AND e.node_id = k.node_id
  AND e.node_type = 'key_memory'
  AND e.category = '';

CREATE INDEX IF NOT EXISTS idx_memory_embeddings_hnsw_cosine_2048
  ON memory_embeddings USING hnsw ((vector::halfvec(2048)) halfvec_cosine_ops)
  WHERE vector_dims(vector) = 2048;

CREATE INDEX IF NOT EXISTS idx_memory_embeddings_hnsw_cosine_2560
  ON memory_embeddings USING hnsw ((vector::halfvec(2560)) halfvec_cosine_ops)
  WHERE vector_dims(vector) = 2560;

CREATE INDEX IF NOT EXISTS idx_memory_embeddings_scope_category
  ON memory_embeddings (user_id, workspace_id, generation_id, LOWER(category))
  WHERE category <> '';

CREATE INDEX IF NOT EXISTS idx_memory_embeddings_topics_gin
  ON memory_embeddings USING gin (topics);

-- 3. Unified per-node search projection eliminating 6-table UNION ALL scans.
CREATE TABLE IF NOT EXISTS memory_search_docs (
  user_id TEXT NOT NULL,
  node_id TEXT NOT NULL,
  workspace_id TEXT NOT NULL,
  partition_id TEXT NOT NULL DEFAULT '',
  generation_id TEXT NOT NULL DEFAULT '',
  node_type TEXT NOT NULL,
  category TEXT NOT NULL DEFAULT '',
  topics TEXT[] NOT NULL DEFAULT '{}',
  subject TEXT NOT NULL DEFAULT '',
  fact_key TEXT NOT NULL DEFAULT '',
  is_superseded BOOLEAN NOT NULL DEFAULT FALSE,
  doc_len INTEGER NOT NULL DEFAULT 1,
  search_text TEXT NOT NULL DEFAULT '',
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  PRIMARY KEY (user_id, node_id),
  CONSTRAINT memory_search_docs_node_fk FOREIGN KEY (user_id, node_id)
    REFERENCES memory_nodes (user_id, id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_memory_search_docs_scope
  ON memory_search_docs (user_id, workspace_id, generation_id, node_type)
  INCLUDE (doc_len);

CREATE INDEX IF NOT EXISTS idx_memory_search_docs_category
  ON memory_search_docs (user_id, workspace_id, generation_id, LOWER(category))
  WHERE category <> '';

CREATE INDEX IF NOT EXISTS idx_memory_search_docs_topics_gin
  ON memory_search_docs USING gin (topics);

CREATE INDEX IF NOT EXISTS idx_memory_search_docs_trgm
  ON memory_search_docs USING gin (LOWER(search_text) gin_trgm_ops);

-- 4. True inverted BM25 postings table (ACID transactional with memory_nodes).
CREATE TABLE IF NOT EXISTS memory_search_postings (
  user_id TEXT NOT NULL,
  workspace_id TEXT NOT NULL,
  generation_id TEXT NOT NULL DEFAULT '',
  node_type TEXT NOT NULL,
  term TEXT NOT NULL,
  node_id TEXT NOT NULL,
  tf INTEGER NOT NULL DEFAULT 1,
  field_boost DOUBLE PRECISION NOT NULL DEFAULT 1.0,
  PRIMARY KEY (user_id, workspace_id, generation_id, term, node_id),
  CONSTRAINT memory_search_postings_doc_fk FOREIGN KEY (user_id, node_id)
    REFERENCES memory_search_docs (user_id, node_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_memory_search_postings_node
  ON memory_search_postings (user_id, node_id);

CREATE INDEX IF NOT EXISTS idx_memory_search_postings_lookup
  ON memory_search_postings (user_id, workspace_id, generation_id, term)
  INCLUDE (node_id, node_type, tf, field_boost);

-- 5. Backfill existing active documents into memory_search_docs + postings.
INSERT INTO memory_search_docs (
  user_id, node_id, workspace_id, partition_id, generation_id, node_type,
  category, topics, subject, fact_key, is_superseded, doc_len, search_text, updated_at
)
SELECT
  s.user_id, s.node_id, n.workspace_id, n.partition_id, s.generation_id, 'summary',
  '', '{}'::TEXT[], '', '', FALSE,
  GREATEST(1, COALESCE(array_length(regexp_split_to_array(BTRIM(s.summary), '\s+'), 1), 1)),
  CONCAT_WS(E'\n', s.summary, NULLIF(BTRIM(COALESCE(s.topic_label, '')), '')),
  s.updated_at
FROM memory_summaries s
JOIN memory_nodes n ON n.user_id = s.user_id AND n.id = s.node_id
ON CONFLICT (user_id, node_id) DO NOTHING;

INSERT INTO memory_search_docs (
  user_id, node_id, workspace_id, partition_id, generation_id, node_type,
  category, topics, subject, fact_key, is_superseded, doc_len, search_text, updated_at
)
SELECT
  f.user_id, f.node_id, n.workspace_id, n.partition_id, f.generation_id, 'fact',
  LOWER(BTRIM(COALESCE(f.category, ''))), COALESCE(f.topics, '{}'::TEXT[]),
  COALESCE(f.subject, ''), COALESCE(f.fact_key, ''), f.is_superseded,
  GREATEST(1, COALESCE(array_length(regexp_split_to_array(BTRIM(f.content), '\s+'), 1), 1)),
  CONCAT_WS(' ', NULLIF(BTRIM(COALESCE(f.category, '')), ''), array_to_string(f.topics, ' '), NULLIF(BTRIM(COALESCE(f.subject, '')), ''), NULLIF(BTRIM(COALESCE(f.fact_key, '')), ''), f.content),
  f.updated_at
FROM facts f
JOIN memory_nodes n ON n.user_id = f.user_id AND n.id = f.node_id
ON CONFLICT (user_id, node_id) DO NOTHING;

INSERT INTO memory_search_docs (
  user_id, node_id, workspace_id, partition_id, generation_id, node_type,
  category, topics, subject, fact_key, is_superseded, doc_len, search_text, updated_at
)
SELECT
  i.user_id, i.node_id, n.workspace_id, n.partition_id, i.generation_id, 'impression',
  '', '{}'::TEXT[], COALESCE(i.subject, ''), '', FALSE,
  GREATEST(1, COALESCE(array_length(regexp_split_to_array(BTRIM(i.description), '\s+'), 1), 1)),
  CONCAT_WS(' ', NULLIF(BTRIM(COALESCE(i.subject, '')), ''), NULLIF(BTRIM(COALESCE(i.evaluation, '')), ''), i.description),
  i.updated_at
FROM impressions i
JOIN memory_nodes n ON n.user_id = i.user_id AND n.id = i.node_id
ON CONFLICT (user_id, node_id) DO NOTHING;

INSERT INTO memory_search_docs (
  user_id, node_id, workspace_id, partition_id, generation_id, node_type,
  category, topics, subject, fact_key, is_superseded, doc_len, search_text, updated_at
)
SELECT
  mi.user_id, mi.node_id, n.workspace_id, n.partition_id, mi.generation_id, mi.item_type,
  '', '{}'::TEXT[], COALESCE(mi.metadata->>'canonical_name', ''), '', FALSE,
  GREATEST(1, COALESCE(array_length(regexp_split_to_array(BTRIM(mi.content), '\s+'), 1), 1)),
  CONCAT_WS(' ', NULLIF(BTRIM(COALESCE(mi.title, '')), ''), NULLIF(BTRIM(COALESCE(mi.metadata->>'canonical_name', '')), ''), mi.content),
  mi.updated_at
FROM memory_items mi
JOIN memory_nodes n ON n.user_id = mi.user_id AND n.id = mi.node_id
WHERE mi.deleted_at IS NULL
ON CONFLICT (user_id, node_id) DO NOTHING;

INSERT INTO memory_search_docs (
  user_id, node_id, workspace_id, partition_id, generation_id, node_type,
  category, topics, subject, fact_key, is_superseded, doc_len, search_text, updated_at
)
SELECT
  cs.user_id, n.id, n.workspace_id, n.partition_id, cs.generation_id, 'segment',
  '', '{}'::TEXT[], '', '', FALSE,
  GREATEST(1, COALESCE(array_length(regexp_split_to_array(BTRIM(cs.content), '\s+'), 1), 1)),
  cs.content,
  cs.updated_at
FROM conversation_segments cs
JOIN memory_nodes n ON n.user_id = cs.user_id AND n.entity_id = cs.id
  AND n.node_type = 'segment' AND n.generation_id = cs.generation_id
ON CONFLICT (user_id, node_id) DO NOTHING;

INSERT INTO memory_search_docs (
  user_id, node_id, workspace_id, partition_id, generation_id, node_type,
  category, topics, subject, fact_key, is_superseded, doc_len, search_text, updated_at
)
SELECT
  k.user_id, k.node_id, k.workspace_id, k.partition_id, '', 'key_memory',
  LOWER(BTRIM(COALESCE(k.category, ''))), '{}'::TEXT[], '', k.key, FALSE,
  GREATEST(1, COALESCE(array_length(regexp_split_to_array(BTRIM(CONCAT(k.key, ' ', k.value)), '\s+'), 1), 1)),
  CONCAT(k.key, ': ', k.value),
  k.updated_at
FROM key_memories k
JOIN memory_nodes n ON n.user_id = k.user_id AND n.id = k.node_id
WHERE k.deleted_at IS NULL
ON CONFLICT (user_id, node_id) DO NOTHING;

INSERT INTO memory_search_postings (
  user_id, workspace_id, generation_id, node_type, term, node_id, tf, field_boost
)
SELECT
  d.user_id, d.workspace_id, d.generation_id, d.node_type,
  tok.term, d.node_id, COUNT(*)::INTEGER AS tf, 1.0::DOUBLE PRECISION
FROM memory_search_docs d
CROSS JOIN LATERAL (
  SELECT LOWER(m[1]) AS term
  FROM regexp_matches(d.search_text, '[[:alnum:]_]{2,}', 'g') AS m
) tok
GROUP BY d.user_id, d.workspace_id, d.generation_id, d.node_type, tok.term, d.node_id
ON CONFLICT (user_id, workspace_id, generation_id, term, node_id) DO NOTHING;
