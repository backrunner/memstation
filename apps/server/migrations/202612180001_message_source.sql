-- Provider metadata is not authoritative. Historical rows have no typed source.
ALTER TABLE messages
  ADD COLUMN message_source JSONB
  CHECK (jsonb_typeof(message_source) = 'object');

ALTER TABLE memory_source_messages
  ADD COLUMN message_source JSONB
  CHECK (jsonb_typeof(message_source) = 'object');
