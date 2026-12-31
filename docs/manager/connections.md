# Connecting and deploying Manager

Manager accesses the MemStation server through its own same-origin API. Target preferences in the browser contain only names and server-registered addresses. Manager exchanges the admin token for a session once at login, then clears the input. It encrypts the upstream admin session cookie and stores it in Redis. The browser holds only an opaque Manager session cookie.

Manager handles connections, sessions, and protocol forwarding. The MemStation server enforces Workspace, Agent, and memory permissions and validates business rules.

## Runtime configuration

Manager reads the following settings at startup. They no longer serve as Vite build arguments.

```sh
# The Manager process must be able to reach this server URL. Browser access is optional.
export MEMSTATION_MANAGER_TARGETS='[{"id":"local","label":"Local","baseUrl":"http://127.0.0.1:8080"}]'
export MEMSTATION_MANAGER_REDIS_URL='redis://127.0.0.1:6379/1'
# Generate this value once and store it as a deployment secret. Reuse it across restarts and replicas.
export MEMSTATION_MANAGER_SESSION_KEY="$(openssl rand -hex 32)"
export ORIGIN='https://manager.example.com'
export NODE_ENV='production'
export BODY_SIZE_LIMIT='32M'
node apps/manager/server.mjs
```

| Setting | Behavior |
| --- | --- |
| `MEMSTATION_MANAGER_TARGETS` | JSON array of up to 50 entries, each with a stable `id`, an optional `label`, and a required `baseUrl`. An empty array leaves no services available for connection. |
| `MEMSTATION_MANAGER_REDIS_URL` | Required in production. Use a separate Redis database to avoid accidentally clearing server tasks or caches. |
| `MEMSTATION_MANAGER_SESSION_KEY` | AES-256-GCM key encoded as 64 hexadecimal characters. Required when using Redis. Rotating the key invalidates existing Target sessions and requires users to reconnect. |
| `BODY_SIZE_LIMIT` | Upload limit for adapter-node. Use `32M` to match the forwarding layer. The Docker image sets this value. |
| `ORIGIN` | Public origin of the Manager entry point, including the scheme and any nonstandard port. Set this explicitly behind a reverse proxy. |
| `MEMSTATION_MANAGER_DEV_PROXY_TARGET` | Development compatibility setting. Registers a single server address when `MEMSTATION_MANAGER_TARGETS` is absent. |
| `PUBLIC_MEMSTATION_DEFAULT_TARGET` | Legacy setting. Registers one Target when neither of the other Target settings is present. The browser can no longer add arbitrary addresses. |

In production, run `pnpm --filter @memstation/manager start` or use `server.mjs` as shown above. This entry point supports origin inference in adapter-node 6 and overrides spoofed client protocol and host headers. It defaults to HTTPS. Set `ORIGIN` explicitly for local HTTP. Graceful shutdown waits for requests to finish and closes Redis connections. Running the generated `build/index.js` directly bypasses these behaviors.

In development, Manager stores sessions in process when Redis is absent. Users must reconnect after a restart. In production, Manager reports that the service is unavailable if Redis or a valid key is missing. It never falls back to in-memory sessions or browser credentials in production.

Manager sets `httpOnly + SameSite=Strict` on its cookie and always sets `Secure` in production. Remote deployments require HTTPS. Target addresses must omit usernames, passwords, query strings, and fragments. Manager binds each session to a stable ID and a normalized Target address. Changing that address requires a new connection.

## Target addresses and network policy

- The server accepts registered IP literals and `localhost` directly for local deployments.
- Other hostnames must resolve exclusively to public addresses by default. For private hostnames, specify an exact IP allowlist in `addresses` or use `allowPrivateNetwork: true` to permit RFC 1918 or ULA addresses.
- Compose uses `http://memstation:8080` with `allowPrivateNetwork: true`. Docker service discovery resolves the name, so the browser never needs to resolve it.
- For each request, Manager validates every DNS result and pins the connection to a validated IP while preserving the original Host header and TLS SNI. It rejects redirects and never forwards arbitrary external URLs.
- Users can select only registered services. Changes to localStorage, request parameters, or connection URIs cannot expand the set of allowed Targets. The server keeps its address policy private.

## Connections and recovery

Use `/manager/session/:target` for login and `/manager/api/targets/:target/*` for application requests. Manager forwards only the supported Admin, GraphQL, Gateway, Memory, and health paths. Login, logout, and session requests must go through the session endpoint.

Manager stores a separate upstream session for each browser and Target. Each session expires after at most eight hours or when the upstream session expires, whichever comes first. Replicas that share Redis and the same key can restore the same browser session. If Redis fails, Manager continues to require authentication. Users can check the connection once Redis recovers. Losing the Redis data requires a new login.

When a Target returns 401, Manager removes only the session used by that request. A late response cannot invalidate a newer login. On logout or connection removal, Manager first removes the local binding and then attempts to call the server's logout endpoint for auditing. Users can still log out locally when the Target is offline. Removing browser preferences leaves server data and registrations intact. Login attempts are limited to 60 per minute per client address and Target. Replicas share counters through Redis.

Browser requests that modify state must come from the same origin. Manager rejects cross-origin fetches. Behind a trusted reverse proxy, configure client address forwarding according to adapter-node settings. Never trust address headers that public clients can spoof. By default, rate limits use the connection's source address.

The proxy preserves SSE streams, cancellation signals, file content types, and range responses. It strips upstream cookies. The upload limit is 32 MiB. Login requests and responses are limited to 16 KiB each. The overall timeout is 120 seconds for application requests and 15 seconds for login checks. Responses serving uploaded files include a sandbox CSP to prevent HTML or SVG from running with Manager page privileges. Disable buffering for streams on the reverse proxy and allow the corresponding request sizes and timeouts.

## Migrating existing connections

Before starting the new Manager, register any Target addresses you want to retain from the browser in `MEMSTATION_MANAGER_TARGETS`. Manager maps existing names and selection preferences to server IDs for matching addresses. It stops using unregistered addresses. The new connection flow ignores upstream cookies previously stored in the browser. Enter an admin token the first time you connect to each service.

If saving fails, the connection dialog preserves nonsensitive input and displays an error. It clears the token after every attempt and prevents duplicate saves or switching the connection being edited while a request is pending. Users can connect and disconnect services independently. If Manager cannot clear a binding when disconnecting all services, it retains the connection list and prompts the user to retry.

The Workspace directory, policy management, access grants, memory, and session pages use explicit Target and Workspace URLs
and fetch data through the Manager server. For scopes, audiences, and event ingestion, see the
[standalone memory service contract](../contracts/memory-service.md). For deployment and automated integration checks, see the
[integration guide](../contracts/independent-memory-integration.md).
