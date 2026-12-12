-- Reading a stream and registering its lease must be indivisible. A worker
-- crash after this script leaves a discoverable active job for the scheduler.
local stream, pending, active = unpack(KEYS)
local group, consumer, queue, job_prefix, now = unpack(ARGV)
redis.call('ZCARD', pending)
redis.call('ZCARD', active)
local result = redis.call('XREADGROUP', 'GROUP', group, consumer, 'COUNT', 1, 'STREAMS', stream, '>')
if not result then return nil end
local entry = result[1][2][1]
local token, fields = entry[1], entry[2]
local id
for i = 1, #fields, 2 do
    if fields[i] == 'job_id' then id = fields[i+1] end
end
if id then
    local job = job_prefix .. id
    if redis.call('HGET', job, 'state') == 'pending' and redis.call('HGET', job, 'queue') == queue then
        redis.call('HSET', job, 'state', 'active', 'stream_id', token, 'next_process_at_ms', '')
        redis.call('ZREM', pending, id)
        redis.call('ZADD', active, now, id)
        return redis.call('HGETALL', job)
    end
end
redis.call('XACK', stream, group, token)
redis.call('XDEL', stream, token)
return {}
