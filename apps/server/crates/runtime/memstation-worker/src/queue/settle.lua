-- A delivery may only settle its own stream ID. When reclaiming stale work,
-- also recheck the timestamp in case a heartbeat raced the scheduler scan.
local job, stream, active, destination, lock = unpack(KEYS)
local group, id, token, state, now, score, retried, message, unique_ttl, completed_ttl, cutoff = unpack(ARGV)
if redis.call('HGET', job, 'state') ~= 'active' or redis.call('HGET', job, 'stream_id') ~= token then return 0 end
local last_seen = redis.call('ZSCORE', active, id)
if not last_seen or (cutoff ~= '' and tonumber(last_seen) > tonumber(cutoff)) then return 0 end
local owns_lock = redis.call('GET', lock) == id
redis.call('ZCARD', destination)
redis.call('XACK', stream, group, token)
redis.call('XDEL', stream, token)
redis.call('ZREM', active, id)
redis.call('ZADD', destination, score, id)
redis.call('HSET', job, 'state', state, 'retried', retried, 'last_error', message,
    'next_process_at_ms', state == 'retry' and score or '', 'stream_id', '')
if state == 'completed' then
    redis.call('HSET', job, 'completed_at_ms', now)
    redis.call('EXPIRE', job, completed_ttl)
    redis.call('ZREMRANGEBYSCORE', destination, '-inf', tonumber(now) - tonumber(completed_ttl) * 1000)
    redis.call('EXPIRE', destination, completed_ttl)
end
if owns_lock then
    if state == 'retry' then redis.call('EXPIRE', lock, unique_ttl)
    else redis.call('DEL', lock) end
end
return 1
