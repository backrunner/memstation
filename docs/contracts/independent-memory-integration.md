# Standalone memory service deployment and Mimic integration

MemStation supports independent event ingestion, asynchronous consolidation, authorized retrieval, and source lifecycle management. Mimic keeps its own chat runtime. Do not also send the same chat to the MemStation Gateway. See [contract 1.0](memory-service.md) for fields and permissions.

## Upgrade and initialization

1. Back up the database, configuration, and current independent deletion journal. Pause writes and background processing, then apply the [versioned migrations](../../apps/server/migrations/) in order. Never infer ownership of historical records from group names or nicknames.
   - The [message source migration](../../apps/server/migrations/202612180001_message_source.sql) adds nullable source fields to original messages and snapshots. Existing rows retain their values. Client metadata is untrusted and cannot supply missing source information.
   - The [ingestion window migration](../../apps/server/migrations/202612180002_ingestion_windows.sql) stores stream bindings, completion progress, and skip status. The migration does not automatically assign historical sessions to new streams. Check acceptance and indexing progress separately using event receipts.
   - To give an existing index entity IDs scoped to each window, [rebuild the index](../architecture/memory-processing.md#observed-windows) from trusted originals. Verify coverage and versions before switching. Keep the previous generation for rollback.
2. Configure `serve`, `worker`, and `scheduler` to use the same database, Redis instance, and independent deletion journal path. Compose shares the `deletion-journal` volume across these roles. Its contents must remain independent of the database backup's recovery point.
3. Only the current data contract is supported. There is no automatic migration or compatibility read path for older deployments. For a fresh deployment, apply the versioned migrations to an empty database and run `memstation seed`. When restoring a backup, retain the original independent deletion journal and run `memstation seed --verify-recovery`. Recovery cannot reach readiness without the journal. Never bypass this check with an initialization flag.
4. Start `serve`, `worker`, and `scheduler`. The data plane and worker remain unavailable until recovery checks pass. The capabilities response reports `memory-disabled`. The service never presents a temporary in-memory store as durable storage.
5. In Manager, create a group or project Workspace, an Agent, permissions, and application credentials. Configure the Integration's platform namespace, source space, observing Agent, and allowed events. Actor membership alone grants no API access. To change the source of an existing binding, revoke the old observation permission and explicitly configure a new binding. Its identity fields cannot be reassigned in place.

`MEMSTATION_DELETION_JOURNAL_PATH` points to the shared JSONL file. Set `MEMSTATION_DELETION_JOURNAL_KEY` to a stable, independent signing key. If it is unset, the service uses `MEMSTATION_MASTER_KEY`. When moving to an explicit journal key, preserve the original signing key so existing entries remain valid. The file must support interprocess locking and `fsync`. The current deployment uses a single instance and a shared persistent volume. No equivalent guarantees are assumed for arbitrary distributed object stores.

## External AI broker configuration

See [server/.env.example](../../apps/server/.env.example) for configuration. Mimic supplies the production broker. The MemStation mock broker is only for contract acceptance tests.

```dotenv
MEMSTATION_MEMORY_AI_BACKEND=broker
MEMSTATION_MEMORY_BROKER_BASE_URL=http://mimic-internal:18490/v1
MEMSTATION_MEMORY_BROKER_CREDENTIAL=<restricted-service-credential>
MEMSTATION_MEMORY_BROKER_SUMMARY_ALIAS=memory.summary
MEMSTATION_MEMORY_BROKER_ANALYSIS_ALIAS=memory.analysis
MEMSTATION_MEMORY_BROKER_EMBEDDING_ALIAS=memory.embedding
MEMSTATION_MEMORY_BROKER_RERANK_ALIAS=memory.rerank
MEMSTATION_MEMORY_BROKER_EMBEDDING_MODEL=<immutable-actual-model-revision>
MEMSTATION_MEMORY_BROKER_EMBEDDING_DIMENSIONS=<configured-dimension>
MEMSTATION_MEMORY_BROKER_EMBEDDING_FINGERPRINT=<index-fingerprint>
```

Set four explicit, distinct role aliases. Restrict broker credentials to those four purposes. They must never authorize chat workflows, memory retrieval, or arbitrary models. MemStation rejects redirects to prevent credential forwarding. Standalone deployments can use the existing provider registry in `direct` mode. When a joint Mimic deployment selects the broker, all memory calls go through it and MemStation stores no separate model provider keys.

| Path relative to the base URL | Contract |
| --- | --- |
| `POST /chat/completions` | OpenAI-compatible, nonstreaming summary and analysis requests. Set `model` to the alias. |
| `POST /embeddings` | Send one `input` and `dimensions`. The actual model, vector length, and fingerprint returned must match the generation profile. |
| `POST /memory/rerank/v1` | Send `version:1,model,query,documents:[{id,text}],top_n`. Return the full `results` array `[{document_id,score}]` with each ID exactly once and finite scores in `[0,1]`. |
| `GET /memory/calls/{call_id}` | Reconcile call status and broker usage. Include the original Workspace, Role, Job, Attempt, and Call-Id. Only terminal states update local records. Repeated reconciliation never reruns inference. |

Every network attempt carries `X-MemStation-Internal-Call: memory-broker-v1`, `X-MemStation-Broker-Version: 1`, Role, Workspace, Job, Attempt, Call-Id, and OTel trace context. The response must match the version and Call-Id, include nonempty Request-Id and Usage-Id values, and supply Model-Version. Embeddings also require `X-MemStation-Embedding-Fingerprint`. When reporting cost, the broker must return Reported-Cost and Currency together. Input and output usage come from `usage.prompt_tokens` and `usage.completion_tokens`. Cache reads and writes use `cached_input_tokens` and `cache_creation_tokens`, respectively. Never add cache reads to total input a second time. See `apps/server/crates/core/memstation-service/src/aibroker/client.rs`.

The broker is authoritative for cost. MemStation keeps call references without counting the same usage again in `TokenUsage`. Each actual retry gets a distinct call ID. An unknown network outcome stays `unknown` and can be reconciled in Manager. The broker must enforce service credential restrictions independently of the client's role header. Joint tests in the Mimic repository use temporary PostgreSQL and Redis instances, the Rust service, the real TypeScript broker, and local fixtures for model providers. Optional local ONNX extraction records belong to the original Workspace and have `usage_authority` set to `local`.

Changing the actual embedding model, dimensions, or fingerprint requires creating and rebuilding a new generation before activation. Changing an alias cannot silently change an existing profile. Mismatches fail immediately. For workspaces with manual corrections or published copies, use the rebuild mode that preserves authoritative records and recomputes embeddings. Activation rechecks sources, revisions, coverage, and failed jobs to avoid overwriting concurrent corrections.

## External identities and visibility

Compute the namespace from `access.user_id` in the capabilities response and the bound Integration ID. All digests use SHA-256 over UTF-8 input and lowercase hexadecimal output. Prefix the digest of `user_id + ":" + integration_id` with `ns-` to obtain the namespace. For a person's ID, prefix the digest of the compact JSON string array `[user_id, namespace, external_id]` with `external-`. For `u`, `i`, and `actor-1`, the resulting ID is `external-f62dd7c4bfdb71ae395b22e4c751e3e543688ae7e481a223239fa7f212709897`. The server validates identity within the write transaction. Nicknames play no part in the mapping.

On the first mention, you can supply `kind` and `external_id` in `mention.author`. When reading a source, check the speaker against `speaker_actor_id` and mentions against `parts[].actor_id`. To query by person, pass internal IDs in `subject_actor_ids`. Only requests authorized for `sources.read` may include original excerpts. Fragments record only the actual speaker. Quoting or mentioning someone confers no permissions.

The `direct` and `private` audiences in `X-MemStation-Audience` must belong to the calling Agent and match the complete membership of exactly one partition. Observation streams and retrieval currently operate at Workspace scope. A nonempty partition disables both `independent_ingestion` and `memory_search`. Bind direct messages to a separate, isolated Workspace if needed. Check the returned `access.partition_id` and never silently widen the audience.

## Mimic adapter sequence

1. The core owns the Workspace, audience, and Integration bindings. Probe the effective capabilities first. Never take trusted scope from LLM arguments.
2. Mimic applies its input retention policy locally. Submit ready messages to `events/batch` and keep the local outbox entries until the receipt is confirmed. Use stable identifiers for each source event and revision. Ingestion can proceed without a bot reply. Bot output requires a confirmed delivery receipt.
3. Poll `ingestions` and display `accepted` and `indexed` separately. By default, a window closes after five minutes of inactivity, at 100 messages, or when it reaches the conservative budget for serialized UTF-8 input, whichever comes first. HTTP ingestion requests never invoke a text model.
4. Once Mimic decides to participate, retrieve using an explicit query, Actor, time, and the audience bound by the core. If retrieval fails, use Mimic's own short context window. Never retry without scope. Access to originals requires a separate permission. Grant `sources.read` explicitly when needed.
5. Propagate source retractions directly. Writing a candidate never supersedes a fact. Deletion operations distinguish read blocking, online cleanup, and backup retention. Mimic tracks `injected`, `usedRefs`, and answer quality itself. A positive `returned_count` alone does not show that an answer used a result.

Private partitions require authorization for both the Agent and the output audience. A group chat audience cannot read memories restricted to direct messages. Sharing across groups uses copies approved by an administrator. The destination inherits no permissions for source messages or the source graph. To delete an entire Workspace, specify each partition explicitly. A single data plane request cannot erase private scopes invisible to the caller.

## Running acceptance checks

Use dedicated PostgreSQL and Redis test databases. The tests create and clean up their own schemas and queues. Never point them at application databases. Default Cargo tests skip the relevant integration cases when external test configuration is missing. Use the following commands to verify that the tests actually exercise the external dependencies.

```sh
export MEMSTATION_TEST_DATABASE_URL='<dedicated-postgresql-url>'
export MEMSTATION_TEST_REDIS_URL='<dedicated-redis-url>'
bash scripts/ci/integration/check-independent-memory.sh
bash scripts/ops/check-memory-recovery.sh
```

The first script saves `contracts.jsonl` and `report.json`. The second uses `pg_dump` and `pg_restore` to restore an older backup and replay the latest deletion journal. Match the client tools to the target PostgreSQL major version. Never ignore errors from unsupported `SET` statements generated by newer clients. The recovery test account needs permission to create and drop test schemas.

The `memstation integration two-groups` subcommand checks two groups. Set `MEMSTATION_URL` and both the A and B variants of `MEMSTATION_WORKSPACE_A/B`, `MEMSTATION_KEY_A/B`, `MEMSTATION_INTEGRATION_A/B`, and `MEMSTATION_SOURCE_SPACE_A/B`. Run `cargo run --manifest-path apps/server/Cargo.toml -p memstation-cli --bin memstation -- integration two-groups` or use the compiled `memstation integration two-groups`. It checks capability probing, duplicate ingestion, finalization, watermarks, retrieval, and isolation of IDs across groups. It requires neither the Gateway nor an admin token. Keep `serve`, `worker`, and `scheduler` running. The credentials for the check require `events.write`, `memory.read`, and `sources.read`. The `--dry-run` flag validates only the sample flow and cannot establish connectivity.

## Deletion journal and backup recovery

1. Stop external traffic and background writes. Restore the database and required attachments. Never overwrite the current deletion journal with an older copy.
2. Supply the latest independent journal and the original signing key. Run `memstation seed --verify-recovery`. It verifies chain order, signatures, and database anchors, replays missing deletions, and clears caches without creating bootstrap accounts.
3. A missing, truncated, mismatched, or unverifiable journal blocks readiness. Restore the correct journal before proceeding. Never use initialization options to bypass the check.
4. Confirm `read_blocked`, `online_cleaned`, and `journal_persisted` on the operation before reopening the service. Invalidation still applies to old generations, late jobs, and published copies.

`backup_status` indicates that older backups must expire under the deployment's retention policy and that the journal governs recovery. **It does not certify physical erasure of content in remote backups.** Operators are responsible for reliable independent journal storage, backup retention periods, and final destruction. Background cleanup removes exported content after 24 hours. Reading an export rechecks sources and revisions and revokes the result if they are no longer valid.

Acceptance testing should cover the PostgreSQL, Redis, and broker contracts, the two-group example with `serve`, `worker`, and `scheduler` running independently, the recovery CLI, and Manager flows on desktop and mobile. When connecting Mimic, use the actual adapter, restricted broker credentials, and a real deployment to test both groups, retractions, reconciliation, and recovery. Mock tests cannot establish actual model quality, capacity, or interoperability between projects.
