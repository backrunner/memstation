# LLM memory generation

The configured LLM generates semantic memories. MemStation also supports lightweight entity mention extraction and hybrid scheduling. Raw source segments receive explicit neutral scores. See [Memory processing and usage](memory-processing.md) for strategies, source boundaries and usage dashboards. Keyword matching, fixed profiles, fact templates and implicit fallbacks have been removed from generation and must stay disabled. Online generative workers, generation rebuilds and Playground previews share the same semantic processing service.

## Model roles and configuration

| Stage | Configuration | Output |
| --- | --- | --- |
| Summary | `SUMMARY_MODEL` / effective user `summary_model` | Summary, topic, keywords, importance and decay factor |
| Analysis | `ANALYSIS_MODEL` / effective user `analysis_model` | Fact, optional Impression, Task/Event/Procedure/Entity/Agent Action/Artifact and semantic relations |
| Key Memory | [Reconciliation worker](#key-memory-reconciliation) | Copies eligible facts from analysis into pending Key Memory entries |
| Raw source segment scoring | Explicit neutral policy | importance=1 and decay_factor=1, with no LLM call |
| Explicit memory scoring | `analysis_model` | Importance and decay factor. Manual Key Memory writes do not invoke this scorer. |
| Vectors | Deployment-wide `EMBEDDING_MODEL` | Embeddings only. This model does not generate semantic facts. |

Model names are configurable and can include a provider prefix. Names without a prefix use the internal default provider. The service never silently switches models or falls back to rules.

## Key Memory reconciliation

The [engineering guidelines](../../AGENTS.md#memory-processing-and-retrieval) require the configured LLM to merge Key Memory. **Implementation gap** — the current worker promotes individual validated facts directly. It does not ask the LLM to consolidate the fact with the existing entry. The fact content becomes the entire value of a pending automatic entry. A later qualifying fact for the same key can replace that value.

The worker reads the conversation's stored facts in the selected generation. It skips superseded facts and requires an allowed `fact_key` with confidence of at least 0.85 or importance of at least 1.4. If the existing entry is manual or confirmed, the worker skips it. The read and upsert are separate operations without a shared version check. An intervening edit can therefore be overwritten. After writing, the worker synchronizes the graph with the promoted fact.

`MEMSTATION_KEY_MEMORY_AUTO_KEYS` defaults to `identity,preferences,projects`. Tool writes require explicit user enablement and are limited by `MEMSTATION_KEY_MEMORY_WRITE_KEYS`, which defaults to `recent_conversation`. The production worker currently combines both lists for automatic promotion. If the combined set is empty, it adds `recent_conversation`. This only makes that fact key eligible. It does not automatically store a conversation ID.

**Configuration caveat** — blank environment values leave the defaults in place. Clearing `MEMSTATION_KEY_MEMORY_AUTO_KEYS` does not disable automatic promotion. A key allowed for tool writes can also be promoted by the worker.

## Processing and validation

1. Conversation finalization, outbox delivery and idempotent jobs follow the existing pipeline.
2. The LLM summarizes original messages with roles and source IDs, structured content and completed extraction artifacts. For long inputs the service splits text at UTF-8 boundaries and uses the LLM to merge summaries hierarchically.
3. The LLM analyzes original sources with the conversation's `session_time` and each message's `occurred_at`. These timestamps follow the static `summary` and `existing_facts` prefix to preserve KV-cache hits. The analysis distinguishes negations, corrections, hypotheses, plans and completed events and attributes statements to their speakers.
   - Resolve relative dates such as “yesterday” and “ten days ago” against the source occurrence time and store them as RFC3339 `valid_from` values. Preserve the original conversation date separately as `source_session_time`. Never overwrite it with processing time.
   - Set `subject` and `subject_scope` explicitly. Allowed scopes are `personal`, `shared`, `group` and `third_party`.
   - Record unfulfilled plans, waitlist entries, price quotes and unresolved requests as `Event` or `Task` entries with a status (`planned`, `pending` or `cancelled`) and an optional time interval. Do not record them as completed facts.
   - Keep each Fact atomic. A fact expresses one proposition and must not bundle unrelated attributes. Assign one primary `category` from `identity`, `preference`, `relationship`, `work`, `health`, `schedule`, `location`, `travel`, `skill`, `finance`, `opinion`, `event` or `general`. Optional `topics` can carry multiple labels. All facts share the same relational and vector stores. Physical separation by topic could cause retrieval to miss facts across topic boundaries.
4. The server strictly validates the JSON schema, allowed categories, finite scores and their ranges, counts, lengths, source quotations and scope. Each derived memory must cite an exact span from a real source. Assistant suggestions cannot substantiate facts about the user. Even an exact quotation can be misinterpreted, so manual corrections remain necessary.
5. Supersession requires an explicit reference to an older fact with the same owner, semantic key and subject. Similar wording alone never triggers an overwrite.
6. Retrieval combines an inverted Okapi BM25 index over `memory_search_docs` and `memory_search_postings`, a high-dimensional `halfvec` HNSW index with `hnsw.iterative_scan` and dynamic `ef_search`, an inverted entity index and bounded graph expansion. Fact representations for embeddings, BM25 and cross-encoder reranking automatically include a structured header with `category`, `topics`, `subject`, `fact_key` and the validity interval. Reciprocal rank fusion (RRF) combines candidates from multiple paths into a broad pool for cascade reranking. Only callers can explicitly supply `categories` and `topics` as soft filters. Open retrieval keeps facts from across topics.
7. After successful analysis of an active generation, the worker queues [Key Memory reconciliation](#key-memory-reconciliation). If no stored fact qualifies, the worker leaves Key Memory unchanged.

PostgreSQL retrieval requires a `ready` node vector whose `embedding_revision` matches the node's current `revision`. The read transaction enables iterative scanning on the connection that executes the query. If fewer than K candidates survive filtering, the same SQL statement ranks candidates by exact distance under the same permissions, version and dimension constraints. Fewer than K results are possible when the authorized scope contains few records. Measure nearest-neighbor recall separately even when the approximate index returns K results.

Deterministic processing handles permissions, source serialization, chunking, stable IDs, citation validation, graph integrity, time decay, ranking and packing context within the token budget. It does not generate semantic facts. A larger `decay_factor` means slower forgetting.

## Failures and retries

- Missing model configuration, timeouts and upstream failures return errors. Invalid JSON, fabricated sources and invalid scores must pass correction or fail the job. Asynchronous jobs use the existing retry mechanism. Rule-generated results never replace stored original conversations.
- Analysis accepts `facts: []`, `items: []` and `impression: null`. It neither writes empty memory records nor creates vector jobs for empty IDs.
- Invalid JSON, schema errors and failed source or value checks share one correction attempt per request. The service asks the configured LLM to regenerate the entire object from the same original sources. Rejected candidates cannot serve as new evidence, and model-controlled field names in errors cannot become instructions. This layer does not retry timeouts or transport errors. A second invalid response returns control to the job retry mechanism. Citation, score and supersession checks stay strict. The service never coerces strings into arrays to repair the response. Parsing uses a fresh temporary object and replaces the result only on success.
- The worker stores the summary after generation and validation. Analysis accumulates validated batches in memory and passes the complete result to the worker for persistence. Neither stage saves a separate generation checkpoint before writing its documents. A job retry can repeat model calls and produce different output. Key Memory reconciliation reads the stored facts again on retry.
- To regenerate memories, review the results in an isolated generation and explicitly activate it. Replaying a job in the original generation does not provide the same isolation from manual edits.
- Original segments remain searchable. Model failures do not require rolling back existing sources or validated summaries.

## Long context

Summary and analysis batch messages in order, targeting 16 KiB and 32 KiB respectively. Each message contributes its body size in UTF-8 bytes plus 64 bytes to the estimate. A single complete message can exceed the target. Each model call has a hard limit of 128 KiB of **input JSON**, including escaping, fields, array separators, source IDs and fixed prefixes. Summary requests reserve space for batch numbers. System instructions and model output are counted separately. See [Output budgets and worker deadlines](#output-budgets-and-worker-deadlines).

- Summary requests use a shared `session_time` for repeated occurrences of the same session timestamp and preserve distinct occurrence times explicitly. Analysis still receives each message's timestamp.
- When a message exceeds the remaining capacity, the service splits it at whitespace near the end of the available space if possible, otherwise at a UTF-8 character boundary. Each fragment occupies its own batch without trimming and retains the original role, sequence number and source. Extracted quotations must be verifiable within one fragment before conversion to byte ranges in the original message's effective body. Assistant and system messages provide context only. Statements spanning fragments cannot be joined into a single quotation.
- The service merges chunk summaries in order, packing consecutive summaries by actual JSON size. A lone summary passes directly to the next round. Each merge must reduce the count by at least one. Failure to make progress or a final model validation failure ends the entire job with an error. For N original chunks, normal processing produces N chunk summaries and requires at most N−1 merge calls, excluding corrections and job retries. `chunk_count` counts only the original chunks. The summary body is limited to 8,192 bytes, the topic to 120 bytes and the keyword list to 24 entries.
- Analysis reuses the summary and sorted active facts across batches. The service fails before sending a request if the fixed prefix alone exceeds the limit, or if it leaves less than the target batch capacity and forces additional splitting. It never trims older facts, historical messages or the end of the input. Supersession references must point to supplied active facts. Relation keys resolve within their own batch. Evaluate semantic completeness across fragments separately.

## Historical data and compatibility

Before upgrading, apply the versioned migrations in order. `202610240005_llm_summary_metadata.sql`, `202610240006_llm_impression_metadata.sql` and `202610240007_llm_fact_metadata.sql` add JSONB metadata to Summary, Impression and Fact for information such as LLM provenance and source quotations. `202610250001_llm_fact_history_metadata.sql` updates the fact snapshot trigger to flatten source metadata in future snapshots. Existing snapshots, including any nested metadata, remain unchanged.

Existing rule-generated memories remain available. An upgrade does not automatically delete data, call models in bulk or replace the active generation. To update old memories, rebuild them in an isolated generation, review the results and explicitly activate that generation. New online extraction and rebuilds both use the LLM.

Workspace, Actor, Agent and audience permissions follow the [independent memory service contract](../contracts/memory-service.md). Extraction cannot broaden the speaker's or caller's permissions.

## Experimental semantic episodes and reasoning settings

After applying `202610250015_semantic_episodes.sql`, set `MEMSTATION_SEMANTIC_EPISODES_ENABLED=true` to enable episode extraction for future processing. It is off by default. Keep the setting consistent across the server and all workers. Disabling extraction preserves stored episodes. Historical memories are never automatically re-extracted, and retrieval can still read previously persisted types.

Episode narratives coexist with facts, summaries and tasks. The LLM supplies status, people, original time expressions and verbatim quotations, all subject to source validation. The service stores the source conversation date separately and never substitutes processing time for event time. Manager supports Semantic episodes in memory type filters and detail views.

`MEMSTATION_MEMORY_REASONING_EFFORT` sets reasoning effort for internal summary, analysis and scoring calls. The default empty value preserves the provider's default. This setting applies only to OpenAI-compatible Chat and Responses models that support the parameter. It leaves proxied user requests unchanged. Check the model's supported values before testing in a dedicated environment.

Enabling episodes keeps the [standard analysis batching rules](#long-context). Each batch can return up to four episodes. A conversation analysis can produce at most 24 distinct episodes after deduplication. Exceeding either limit fails validation.

Raw text indexing uses bounded UTF-8 slices and retains source byte ranges. Upgrades and ordinary rebuilds that preserve existing sources do not automatically reslice older indexes. Plan a separate migration for historical sources.

## Evaluation

Use the [manual evaluation guide](../../apps/server/tests/eval/README.md) to check source coverage, answers, failure rates and latency with real models. Deterministic fixtures verify contracts and reliability. They do not measure real model quality. Store run reports, failed responses and program output in ignored local directories outside the product documentation.

## Output budgets and worker deadlines

Set `MEMSTATION_MEMORY_MIN_OUTPUT_TOKENS` (default 16,384) and `MEMSTATION_MEMORY_MAX_OUTPUT_TOKENS` (default 65,536) to values the upstream model supports. The memory client enforces a minimum of at least 512 tokens and raises the effective maximum to that minimum if necessary. It uses the effective minimum for a nonpositive request and clamps positive requests to the effective range. With the defaults, summaries, analysis and scoring each request 16,384 output tokens. The summary records reasoning effort and configured output limits in its generation policy identifier.

`MEMSTATION_MEMORY_LLM_TIMEOUT_SECONDS` defaults to 300 seconds, with a minimum of one second. Internal model adapters and the broker HTTP client use this timeout. Each direct model call, including a correction, has its own deadline. The memory client does not retry solely because the provider reports an output length limit. If truncation leaves invalid JSON, the [single correction attempt](#failures-and-retries) uses the same output budget.

Manual retrieval, observed-history and QA evaluations are documented in [the evaluation guide](../../apps/server/tests/eval/README.md). Dataset files, selections, model outputs and reports remain under ignored `.agents/archive/` and `.artifacts/`; diagnostic cohorts are for locating mechanisms and are not representative benchmark scores.

Native images, audio and other attachments follow the selected model and transport capability policy. Supported media is attached to Summary/Fact requests; unsupported media becomes a text marker and cannot support a fact. See [Native media input](multimodal-input.md).

## Episode batch context

Each analysis batch receives the shared summary and active facts. Raw source
windows do not overlap across batches. An episode must cite user or tool
evidence in its own batch. Assistant and system messages are marked
`context_only` and cannot support an episode. The service skips batches
with no eligible evidence. For split messages, it translates each quotation
back to byte offsets in the original message body.

The service validates each batch against a copy of the accumulated analysis
state and accepts its changes only after validation succeeds. The worker
receives the result after all batches pass. A job retry can repeat earlier
model calls. Episode IDs are scoped to a generation and derived from the
conversation ID, episode key and content. They do not establish event
identity across sessions.

Ambiguous antecedents remain uncertain. The model must distinguish plans,
cancellations and completed outcomes. Fixture tests check these contracts.
Assessing LOCOMO accuracy requires a separate paired evaluation with fresh
ingestion and a frozen reader and judge.
