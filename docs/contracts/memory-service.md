# Standalone memory service integration contract 1.0

This contract covers the current MemStation data plane and administration interfaces. Full Run scheduling, context handles, and automatic group history backfill by the Gateway remain future extensions with no callable interfaces in this contract. Mimic retains its own AI runtime, short-term context window, participation decisions, delivery state, and context budget. Independent ingestion and retrieval bypass the MemStation Gateway.

See the [integration guide](independent-memory-integration.md) for deployment, broker configuration, automated checks, and recovery.

## Authentication and scope

Authenticate data plane requests with a MemStation Agent API key in `Authorization: Bearer <memory service credential>`. MemStation uses a separate credential to call the external AI broker. Neither credential is a model provider key. The data plane rejects admin tokens.

| Field | Semantics |
| --- | --- |
| `X-MemStation-Workspace` | Authorized Workspace ID. If omitted, the service uses the credential or Agent default. The body cannot specify the owner. |
| `X-MemStation-Audience` | Optional JSON such as `{"kind":"workspace"}` or `{"kind":"direct","actor_ids":["actor-id"]}`. The host core supplies this field. Never delegate it to the LLM. |
| `Idempotency-Key` | Stable request identifier for event batches, window creation, forget, retract, and export. |
| `partition_id` | Selects a partition in the bound Workspace. An empty string selects the Workspace audience. A private partition requires both an authorized Agent and an exact match for the entire output audience. |
| `expected_revision` | Compare-and-swap (CAS) precondition for finalization, candidate review, publication retraction, and administrative corrections. It cannot force an overwrite. |

The service rejects multiple values for the same HTTP header and invalid audience JSON. gRPC uses the same metadata names in lowercase. Authorization precedes reads. Nicknames, roles, metadata, and Workspace or Actor text in messages confer no permissions. The service filters candidates by Workspace, partition, and query conditions before selecting the top k. After reranking it rereads the sources and records and rechecks current permissions. Administrative reads of private data require an explicit partition and are audited.

Actor membership and Agent permissions are modeled separately. External identities map through the Integration namespace bound by an administrator. Display names carry no authority. Matching names cannot authorize queries across workspaces. `GET /api/v1/capabilities` lists only the current scope.

With `memory.read` alone, an Agent can retrieve derived records and source version identifiers. Reading original excerpts or quoted text also requires `sources.read`. An explicit excerpt request without that permission returns 403. A lookup of an individual record outside the caller's visibility returns 404. Gateway injection, tool retrieval, and detail views enforce the same rules. Approved derived records can still contain information from the originals. Grant read access according to the sensitivity of the content.

## Data plane endpoints

| HTTP | Permission | Response and behavior |
| --- | --- | --- |
| `GET /api/v1/capabilities` | Valid application credential | Returns the version, effective capabilities, current access, runtime, limits, and status (`ready` or `memory-disabled`). |
| `POST /api/v1/events/batch` | `events.write` + Integration grant | Returns a 202 receipt. The source event, message projection, and outbox entry commit in one transaction without a text model call. |
| `POST /api/v1/conversations` | `events.write` | Returns 201 with the window. The body specifies Workspace, Integration, external space, thread, and partition. |
| `GET /api/v1/conversations/{id}` | `events.write` | Returns the window ID, stream, revision, and status. |
| `POST /api/v1/conversations/{id}/finalize` | `events.write` | Send `{"expected_revision":n}`. Returns 202. Repeated finalization of the same revision is idempotent. |
| `GET /api/v1/ingestions/{id}` | `events.write` + current Integration grant | Returns contiguous watermarks, generation, stage, and failure status for the same user, Workspace, and partition. |
| `POST /api/v1/memory/search` | `memory.read` | Accepts `query`, `subject_actor_ids`, `date_from`, `date_to`, `top_n`, and other supported filters. Returns `records` and `trace`. |
| `GET /api/v1/memory/records/{node_id}` | `memory.read` | Returns the application record for the node, its generation, and its revision. Hidden IDs return 404. |
| `GET /api/v1/sources/{message_id}` | `sources.read` | Returns the content, subjects, and references for the current valid revision. Invalidated content is inaccessible. |
| `POST /api/v1/memory/candidates` | `candidates.write` | Proposes a tool candidate without writing a fact directly. Specify `kind`, `content`, `subject_actor_ids`, and `source_refs`. |
| `GET /api/v1/memory/candidates[/{id}]` | `candidates.write` | Returns candidates and processing outcomes. For lists, set `after` to the last ID on the previous page. Maximum 100 entries per page. |
| `POST /api/v1/sources/retract` | `sources.retract` | Send `{"source_refs":[...]}`. Returns a trackable deletion operation. |
| `POST /api/v1/memory/forget` | `memory.forget` | Specify `source_refs`, `node_ids`, `actor_id`, or `workspace` with `partition_id`. Blocks reads before asynchronous cleanup. |
| `POST /api/v1/exports` | `memory.export` | Returns an export operation for the selected partition. Results expire after 24 hours. Downloading rechecks the sources. |
| `GET /api/v1/operations/{id}` | Corresponding deletion, retraction, or export permission | Returns `read_blocked`, `online_cleaned`, `journal_persisted`, `backup_status`, failure details, expiration time, and the result. |
| `GET /api/v1/usage` | `usage.read` | Lists direct, broker, and local extraction calls in the authorized Workspace and partition. Filter by stage, policy, model, status, or time. Set `after` to the last ID on the previous page. Maximum 100 entries per page. |
| `GET /api/v1/usage/summary` | `usage.read` | Aggregates counts, duration, input, output, and cache details over the entire interval by call start time at the service. Costs come from upstream reports on call records. Missing prices remain unknown. See [memory processing and usage](../architecture/memory-processing.md). |
| `POST /api/v1/usage/{id}/reconcile` | `usage.read` | Reconciles broker calls in the `unknown` state for this Workspace and the current partition. An unknown outcome cannot establish zero cost. |

A forget request with `workspace:true` covers the entire selected partition. Hidden private partitions remain untouched. Deleting every partition requires an explicit administrative action for each one. Export permission alone grants no access to original text. Without `sources.read`, exports omit original segments, evidence text, and source metadata while retaining derived content and `sourceRefs`. Ordinary recall and inspection follow the same boundary.

Capability keys include `server_isolation`, `multi_workspace`, `private_audience`, `memory_search`, `independent_ingestion`, `actor_attribution`, `external_actor_mentions`, `batch_idempotency`, `source_retraction`, `forget`, `source_read`, `processing_watermarks`, `candidates`, `candidate_review`, `memory_inspect`, `recall_explanation`, `usage`, `broker`, `export`, and `publishing`. The server isolates data by owner, Workspace, and partition. Only interfaces with administrative privileges advertise publishing and approval. All capabilities are disabled if storage or deletion recovery is unavailable. Direct mode never advertises broker usage support.

## Events, sources, and windows

An administrator first configures the Integration, external space binding, observing Agent, and allowed event types. Each batch must specify the authorized Workspace, Integration, and external space. All events in the batch share a source stream. External observation currently accepts only a Workspace audience and rejects a nonempty `partition_id`. Fetching or finalizing a window and reading a receipt all recheck the Integration grant. Other Agents in the same Workspace cannot read processing status with only a window or receipt ID.

```json
{
  "workspace_id": "ws-group-a",
  "integration_id": "integration-chat",
  "external_space_id": "platform-room-a",
  "thread_id": "topic-1",
  "events": [{
    "event_id": "event-9001",
    "type": "message.created",
    "source_message_id": "platform-message-501",
    "source_revision": 1,
    "speaker": {"kind":"human","external_id":"member-42","display_name":"Lin"},
    "occurred_at": "2026-10-25T10:00:00Z",
    "parts": [{"type":"text","text":"I recently started learning photography."}]
  }]
}
```

`parts.type` accepts `text`, `quote`, `mention`, and `media`. Quotes and mentions retain their type markers. Supplied quotation text forms part of the input for this observation. Structural validation proves neither the quoted person's identity nor the authenticity of the quotation. Both `reply_to` and quotation sources use SourceRef. Observations with media also require the corresponding type and Workspace checks. Original-source replay scores only the explicitly declared text or image descriptions.

A node ID in `/memory/records/{id}` is an opaque string. URL-encode it as one path segment. The server decodes it exactly once and never infers structure from colons, percent signs, or other characters. Workspace and partition authorization still applies.

SourceRef consists of `workspace_id/message_id/revision/part_index/span`. A `span` is a half-open range `[start,end)` of Unicode code points within a single content block. UTF-8 byte offsets and JavaScript UTF-16 indices are invalid here. Model extraction uses valid original excerpts and validates `subject_actor_ids`. The `support_kind` field distinguishes direct statements, quotations, `model_inference`, and `human_attestation`.

The Integration and source message ID identify each external message. Resending the same batch with a stable `Idempotency-Key` returns the original receipt. Reusing the key with different content rejects the entire batch with 409. Each batch contains 1 to 100 events with up to 64 content blocks per event. Each text block is limited to 64 KiB. Text and media descriptions together are limited to 1 MiB per batch. The HTTP body limit is 2 MiB. Source revisions increase monotonically. A deletion that arrives first still creates a tombstone.

Supply a new complete projection and `event_id` for `message.edited`. A `message.deleted` event carries no content. The transaction invalidates the source and derived records directly, independently of semantic model availability. Bot speakers require both `delivery_status:"confirmed"` and `delivery_receipt`. Drafts, sends with `unknown` status, and internal plans cannot count as utterances. Submit tool or human observations as candidates. Never fabricate group messages.

If an event is resubmitted under a new batch key, duplicates retain the original message ID and sequence number without advancing the watermark. A different event ID cannot rewrite the same revision of the same message. Deleted messages reject replacement content. Document writes recheck the Workspace, partition, revision, and content block of explicit sources. Stale jobs cannot write records again after source invalidation. The indexed watermark must never exceed the accepted watermark.

A window is finalized after five minutes of inactivity, at 100 messages, or when it reaches `MEMSTATION_INGESTION_WINDOW_BUDGET`. The budget counts serialized UTF-8 bytes. You can also fetch the current window revision and finalize explicitly with `expected_revision`. Finalization and the outbox write share one transaction. Edits and retractions isolate the old window and move messages that are still valid to a repair window.

```json
{
  "id":"receipt-id","workspace_id":"ws-group-a","stream_id":"stream-id",
  "generation_id":"generation-id","accepted_sequence":12,"indexed_sequence":8,
  "status":"processing","stage":"analysis.extract","retry_count":0,"dead_letter":false,
  "events":[{"event_id":"event-9001","status":"accepted","message_id":"internal-source-id","sequence":12,"conversation_id":"window-id"}]
}
```

HTTP 202 confirms acceptance. Before searching for memories that depend on those events, verify `status=complete`, `stage=indexed`, and `indexed_sequence >= accepted_sequence` for the same `stream_id`, partition, and `generation_id`. Watermarks advance only through a contiguous prefix of completed work. Earlier failures block progress even if later windows finish first. Inspect `retry_count`, `next_retry_at`, `failure_code`, and `dead_letter` to diagnose failures. Callers with permission to read originals can query valid messages immediately.

Before switching to a rebuilt index, the service rechecks all finalized observation windows that remain valid and their vector versions. After the switch, read the receipt again and use the new generation ID. Each fragment binds only to the range of messages it covers. Node IDs, window IDs, and source message IDs have separate meanings. Never construct one type of ID from another.

## Memory, retrieval, and lifecycle

The unified record includes `workspace_id/subject_actor_ids/kind/content/source_refs/visibility/valid_from/valid_to/revision/status` and retains `type`, `node_id`, and `generation_id`. The `kind` field gives precedence to the candidate's explicit business type. Existing records preserve their original `type`. Historical attribution to people is never inferred again. The `visibility` field is `workspace` or `private`. Read the specific audience policy through the administration API. Existing `summary`, `fact`, `impression`, and `key_memory` entries and extended record types share the same MemoryNode representation, revision history, supersession chain, and vector engine.

Retrieval accepts `query_id`, an explicit `query`, `subject_actor_ids`, and time filters. The trace includes `query_id/provider_request_id/provider_calls/latency_ms/returned_count/eligible_count/watermarks/watermarks_partial/degraded/failure_code/score_definition`. Provider scores retain their original meanings. Similarity and reranking scores do not measure factual confidence. Mimic records `injected_count`, `usedRefs`, and answer quality. On failure, the host may use its own short context window. It must never broaden the search scope.

Candidate `kind` values are `fact`, `preference`, `event`, `relationship`, `group_habit`, `summary`, and `inference`. An administrator must supply `confirmed_kind` before approving a pending inference as a formal record. Approval and rejection require `expected_revision`. Correction candidates also include `target_node_id` and `target_revision`. Conflicting CAS operations preserve the user's draft.

A candidate must be `pending` and its revision must match the review request. Approval writes the document, index, and review result in one transaction. A second review of a decided candidate returns a conflict. Each export covers the current Workspace and partition and fails explicitly above 1,000 documents or 500 Key Memory entries. Asynchronous cleanup involving a source, Actor, or Workspace stays `pending` until the worker finishes. Dispatch failures are recorded as `failed`.

Publishing requires explicit administrator approval of the destination copy. The destination inherits no access to the original source text, Actor profiles, or graph. Without an explicit `actor_mapping`, the destination Workspace is the subject. Source changes suspend the copy. Use `replaces_publication_id` and `expected_publication_revision` to approve it again. A published copy cannot be republished. Retracting a copy has its own deletion operation and recovery journal.

Forget and retract operations first block access to sources, derived nodes, published copies, and related exports. Background jobs clean up vectors, relations, aliases, snapshots, attachments, and caches. Records with multiple sources are isolated in full until the remaining sources have been processed again. Deleting an Actor removes contributions within that scope and any unused display names or external identities. Identities still used in other workspaces or partitions remain intact. Late workers, index rebuilds, and recovery all check the authoritative invalidation state.

## Administration and transport

The read-only `semantic_episodes_enabled` field in `GET /api/admin/config` indicates the semantic episode policy loaded by the running service. External evaluations check this field against the declared policy.

The HTTP administration root is `/api/admin/workspaces/{workspace_id}/lifecycle`. It covers records, sources, ingestion receipts, candidate review, publishing and retraction, forget requests, exports, operations, usage reconciliation, the overview, job replay (`jobs/{id}/replay`), and capabilities. It also supports rebuilding, activating, and discarding index generations. Routes for Integrations, partitions, Agents, and grants live under `/api/admin/workspaces/{workspace_id}`. All routes share the application service layer. Administrative login uses a server-side session.

The administrative overview encodes each collection's position independently in `after` and returns `next_cursor`. An ID in one list cannot skip entries in another. Candidates, publications, and usage use `after=<last ID>`. The configuration directory returns only the current Workspace's Integration and partition bindings. Manager supports partition selection, integration setup, Actors and sources, watermarks and failed job replay, candidate review with CAS, publication preview and retraction, deletion and export, brokers, and index generations.

gRPC adds `MemoryDataService` and `WorkspaceAdminService`. The existing `MemoryService.Search` uses the shared retrieval pipeline. Messages, receipts, revisions, and watermarks have dedicated protobuf fields. The `recall_trace` field in `SearchResponse` preserves exact `int64` values. The older `trace` Struct exists only for compatibility displays. Never read watermarks from its floating-point fields. The administration schema is `apps/server/schemas/graphql/memory_admin.graphqls`. Query and Mutation use the same services. GraphQL `Long` carries revision and sequence values.

| HTTP | gRPC | Stable meaning |
| --- | --- | --- |
| 400 | InvalidArgument | Invalid event, field, or candidate |
| 401 | Unauthenticated | Invalid application credential |
| 403 | PermissionDenied | Missing permission or unavailable audience |
| 404 | NotFound | Missing or invisible in the current scope |
| 409 | AlreadyExists | idempotency_conflict |
| 409 | Aborted | revision_conflict |
| 429 | ResourceExhausted | Rate limit exceeded |
| 503 | Unavailable | memory_unavailable / memory_recovery_pending |

GraphQL reports the corresponding `extensions.code` and never masks authorization or processing errors with empty lists. The existing Personal Gateway protocol remains supported. Historical data belongs only to its original Personal Workspace. The service never guesses group, Actor, or private audience assignments. New source reads and independent ingestion require explicit authorization.
