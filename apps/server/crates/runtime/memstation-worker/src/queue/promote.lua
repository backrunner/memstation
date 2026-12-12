-- Manual replays and scheduled promotions race on this same state transition.
local job, source, pending, stream, lock = unpack(KEYS)
local id, state, now, manual, ttl, unique = unpack(ARGV)
if redis.call('HGET', job, 'state') ~= state then return 0 end
local due = redis.call('ZSCORE', source, id)
if not due or (manual == '0' and tonumber(due) > tonumber(now)) then return 0 end
if unique ~= '' then
    local owner = redis.call('GET', lock)
    if owner and owner ~= id then
        if manual == '0' then
            local next_at = tonumber(now) + 5000
            redis.call('ZADD', source, next_at, id)
            redis.call('HSET', job, 'next_process_at_ms', next_at)
        end
        return 0
    end
end
redis.call('ZCARD', pending)
redis.call('XADD', stream, '*', 'job_id', id)
redis.call('ZREM', source, id)
redis.call('ZADD', pending, now, id)
redis.call('HSET', job, 'state', 'pending', 'next_process_at_ms', '')
if state == 'archived' and redis.call('HGET', job, 'retried') == redis.call('HGET', job, 'max_retry') then
    redis.call('HSET', job, 'retried', 0)
end
if unique ~= '' then redis.call('SET', lock, id, 'EX', ttl) end
return 1
