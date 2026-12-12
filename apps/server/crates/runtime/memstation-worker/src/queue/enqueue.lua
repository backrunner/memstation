-- Publish the stream entry, its indexes and its dedup owner in one round trip.
-- Check key types before writing. Redis script errors do not roll back writes.
local queues, job, pending, stream, lock = unpack(KEYS)
local id, queue, kind, unique, payload, max_retry, now, ttl = unpack(ARGV)
if unique ~= '' and redis.call('EXISTS', lock) == 1 then return 0 end
redis.call('SCARD', queues)
redis.call('ZCARD', pending)
if redis.call('EXISTS', job) == 1 then return redis.error_reply('job id collision') end
redis.call('XADD', stream, '*', 'job_id', id)
redis.call('HSET', job, 'id', id, 'queue', queue, 'task_type', kind,
    'unique_key', unique, 'payload_json', payload, 'state', 'pending',
    'max_retry', max_retry, 'retried', 0, 'enqueued_at_ms', now)
redis.call('SADD', queues, queue)
redis.call('ZADD', pending, now, id)
if unique ~= '' then redis.call('SET', lock, id, 'EX', ttl) end
return 1
