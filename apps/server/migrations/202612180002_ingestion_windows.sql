-- No backfill from client metadata. Only events projected transactionally by
-- the observer get a stream and can participate in indexing progress.
ALTER TABLE conversations
  ADD COLUMN ingestion_stream_id TEXT,
  ADD COLUMN ingestion_progress JSONB NOT NULL DEFAULT '{}'::jsonb,
  ADD CONSTRAINT conversations_ingestion_stream
    FOREIGN KEY (user_id,workspace_id,ingestion_stream_id)
    REFERENCES memory_streams(user_id,workspace_id,id);
CREATE INDEX conversations_ingestion_lookup ON conversations
  (user_id,workspace_id,ingestion_stream_id) WHERE ingestion_stream_id IS NOT NULL;
CREATE INDEX window_source_lookup ON ingestion_window_sources
  (user_id,workspace_id,source_message_id,conversation_id);

ALTER TABLE source_events ADD COLUMN processing_skipped BOOLEAN NOT NULL DEFAULT false;
CREATE INDEX source_event_processing_window ON source_events
  (stream_id,processing_conversation_id,sequence_num);
CREATE INDEX actor_identities_local_actor ON actor_identities (user_id,actor_id);
