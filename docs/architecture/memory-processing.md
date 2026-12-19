# Memory processing and usage

MemStation supports two extraction engines under one source, scope and storage
contract. The deployment policy is explicitly `generative` (default),
`lightweight`, or `hybrid`. Server and worker roles must use the same configuration.
An unavailable encoder or LLM fails its task; neither silently switches engines.

## Processing policies

All policies index retained original text before narrative summarization and
semantic analysis. Source indexing materializes message parts without calling a
generation, media-extraction or scoring model. Embedding tasks run independently.
Raw segments use explicit neutral importance/decay values of 1, with
`score_reason=neutral_source_policy`; these are ranking defaults, not semantic
importance judgments. LLM-derived records retain their validated model scores.

| Policy | Local encoder | Generative processing |
| --- | --- | --- |
| `generative` | Always used for source entity indexing | Existing summary, direct-original-source analysis and Key Memory consolidation |
| `lightweight` | Exact entity mentions and a routing classification | Not requested |
| `hybrid` | Same grounded observations | Model signal, unsupported attachment input or a reproducible audit sample promotes the original conversation |

Lightweight records are `entity` observations whose `interpretation` is
`source_mention`. They preserve the exact source quote, code-point SourceRef and
UTF-8 evidence offsets. They do not assert user preferences, completed events,
actor identity, canonical entity equivalence or fact supersession. Assistant
messages are not admitted as user evidence. Relations and durable semantic facts
remain in the validated generative path; no keyword/template fact fallback is
restored. Recognized names never become Actor IDs through string matching. In lightweight
mode, explicit Key Memory writes preserve supplied/default scores and do not
invoke the scoring LLM; this does not create inferred facts.

The encoder receives only source text windows and the configured inference
identity, not persistent user/workspace IDs, benchmark IDs, answers or labels.
Windows have at most 512 code points with 64-code-point overlap, at most 256
windows per request. Overflow fails explicitly after original indexing. Responses
are limited to 1 MiB, and checkpoints to 4 MiB. Returned model revision,
splitter, spans, confidence ranges and record counts are validated before writes.
Overlap mentions are deduplicated by exact original source position.

The hybrid signal threshold is configurable and **not a calibrated probability
of semantic correctness**. An empty entity list alone never suppresses promotion.
Audit sampling is deterministic and scope/source/policy bound. The semantic text
budget applies to the promoted original conversation, retaining neighboring
speaker turns and dates rather than sending only extracted names. A budget block
is `deferred_budget`; a nonselected hybrid conversation is `deferred`.
Lightweight mode is `not_requested`. These states are distinct from successful
semantic processing. The default stays generative until a workload-specific
paired evaluation justifies another policy.

Original indexing records `source_index_status=stored`; this means relational
source records exist, not that every asynchronous vector has completed. Model
calls, indexing jobs and semantic progress are separate. Operational task replay
can retry failures after correcting configuration. Explicit generation rebuilds
also use the configured policy and immutable retained snapshots; historical data
is not automatically deleted or rebuilt when changing policy.

Validated local extraction checkpoints are persisted with first-writer-wins
semantics. Their identity includes the exact source revision/content, generation,
model/weight revision, splitter, schema version, threshold and audit/budget policy.
Replay validates persisted spans again. Source checkpoints are storage internals,
excluded from public conversation and memory metadata. Source deletion and
generation disposal continue through existing lifecycle controls.

## Observed windows

See the [upgrade and recovery guide](../contracts/independent-memory-integration.md#升级与初始化)
for the message and snapshot provenance fields and the stream progress migration.

The event API preserves the Integration namespace, external thread, original
speaker and occurrence time. A confirmed bot delivery becomes an assistant
turn. Client metadata cannot supply provenance. A raw segment links only
the message parts in its sequence range. An edit retires the previous window
and schedules its remaining live messages for indexing. A tombstone prevents
a late create or an old embedding task from restoring withdrawn text.

Segments, lightweight mentions, summaries and generated records carry
the same source conversation revision. Derived records may depend on all
messages in a window for invalidation. Only text actually displayed to a
reader counts as visible source evidence.

Canonical entity retrieval matches names within an authorized scope. The
generated node identity includes the user, workspace, entity kind and
normalized name. Each observed window owns its occurrence and quote evidence.
A retry keeps the same node. Retiring one window leaves other occurrences
searchable. A fresh index generation has distinct node IDs. Rebuild an
existing index from verified originals to apply the new identity scheme to
historical records. Leave older generations intact for rollback.

Each stream has two positions. The accepted position advances on commit.
The indexed position is the longest consecutive prefix whose surviving
windows are processed and whose required node revisions have been embedded.
A failed or incomplete earlier window blocks later completions. Track the
generation together with the positions. See the [event contract](../contracts/memory-service.md#事件来源与窗口).

### Rebuilding an observed index

The Worker enumerates closed conversations in stable pages and pins the
snapshot identity and hash before processing. It checks that the original
conversation still matches, retains its revision and start time, and reuses
the deployment's extraction policy. Raw fragments, mentions and generated
records have generation-scoped identifiers. Source and graph readers use
the selected generation for every lookup.

A rebuilt window records the exact set of node IDs and revisions acknowledged
by the vector store. It cannot move the live prefix while the build is inactive.
Activation and rollback recheck all current closed observed windows before
switching generations. An incomplete build or changed revision leaves the
current generation in place. With pgvector the write and the transition to
`ready` share one conditional database statement.

## User turns in injected context

The gateway selects whole records and complete user messages from up to 128
authorized candidates. The separate Key Memory lookup keeps priority.
The search API returns full records at the requested limit.

For a quantity question the gateway can check a missing opening. Each
matching fragment contributes at most its first verified user position.
Repeated positions in overlapping fragments count once. With a requested
result count of N, sources compete for lookup in this order.

1. Two distinct positions in the first 2N ranked results.
2. One position in the first 2N and another in the next 2N.
3. Three distinct positions in the second band alone.
4. An adjacent segment in the leading band repeats a top-N hit, and a
   later segment in the ranked pool independently supports that source.

One batched lookup fetches at most one opening per conversation, bounded
by N and the unused slots in the 128-candidate pool. This requires no
extra search or model inference. The opening must match the authorized
workspace partition, user, generation, conversation, positive revision,
node and segment index. Conflicting scopes prevent the join. The gateway
rechecks active status, content hash and user spans. A detailed report,
payment or first-person activity can supply excerpts. For non-additive
questions a current state can also qualify. A fetched opening cannot
introduce an unselected reply or change the search ranking.

Whole records can use the full budget for questions about previous replies or
conversations. Otherwise, even when the leading results fit, two or more
additional verified payment statements matching the subject can require
space for excerpts. One additional statement can also qualify if a verified
payment in a different leading conversation shares a subject term with it.
An isolated competing charge excluded by the payment rules does not qualify
on its own. Overlapping positions from the same revision count once.
This single-statement rule skips proposed and reported amounts in the query.
The gateway checks their size together with the reading
guidance before spending the remaining budget on replies. For frequency,
matching activity reports from separate conversations can also justify
reserving space for unseen positions. Overlap costs no extra space.
For reply recall under budget pressure, the first three ranks stay fixed.
If the two strongest exchanges are close together in the same verified source, one complete
exchange that fills the gap or follows the pair can move to fourth place.
This move cannot cross a record of another type, source or revision, or a
record with unverifiable message boundaries.

For other crowded results, the gateway reserves room for excerpts when at
least two exchanges contain shorter verified user turns. When authorized raw
segments coexist with derived typed records, the gateway keeps an un-crowded
segment candidate pool, omits entity mentions and redundant summary/impression
records already covered by segment candidates under default `<= 2,048`-token
budgets, and filters derived candidates by retrieval relevance against the
leading hit so off-topic companions do not enter primary slots. It first packs
`KeyMemory` and verbatim segments/excerpts, suppresses non-superseding derived
records whose cited `source_quotes` are already visible verbatim in the packed
segments of the same conversation, prioritizes distinct uncovered conversations
in spare slack before trading space under a `<= 20%` complementary cap (`<= 128`
tokens per item, `<= 6` items), and tags derived lines with `recorded`, `scope`,
and non-active `status` provenance. Of the remaining space, one share per
competing exchange is calculated and one such share is available for whole
replies. The excerpt reservation is capped at 12 KiB. Original segments retain
their relative relevance order in this case.

The estimator takes the larger of UTF-8 bytes divided by four rounded up and
twice the whitespace-delimited word count. Headers, dates, speaker labels and
reading guidance count toward the same limit. The estimator is provider
independent. Use provider usage records for actual input token counts.

Indexing records user and assistant positions in `user_turn_spans` and
`assistant_turn_spans`. Each entry carries the original sequence number and
UTF-8 byte range from the structured message. Before quoting, the gateway verifies the
segment hash, ordered message boundaries and sequence range. It skips duplicate
turns across overlapping segments. Unverified segments remain eligible as whole
records. Excerpt views carry `excerpt_sequences` and omit the full segment's
hash, byte ranges, overlap boundaries and per-message maps. They leave the
stored source intact.

### Exact repeats in a full window

Two conversations can contain exactly the same dialogue. The gateway
can show a repeated reply once when it needs room for a missing
first-person account about a quantity or a difference. It keeps the
first full exchange and each original user message from the other one.
Each user message retains its own source label and local time. This
selection never merges events or changes the stored conversations.

The two full segments must match byte for byte, including their verified
user and assistant boundaries. Each must have one reply, a separate
conversation, a known revision, matching generation and partition, and
valid source dates. A named speaker, a recognized date or quantity in the
reply, a request for the reply itself, or insufficient space keeps the
ordinary selection intact. This check applies only before excerpts have
been allocated. The new account needs a combination of query terms
missing from the visible statements. A wider window must restore the
original segment before allocating the savings to anything else.

Inventory questions get a separate check after ordinary expansion. A
verified reply to a general request may repeat word for word across
conversations even when the requests differ. The gateway can omit up to
three later copies outside the first three records. It keeps a complete
exchange, the original question from each other record, its source and
its date. It checks both speaker boundaries and timestamps. Replies
with recognized quantities, dates or prices stay in place. The space
can only go to a supported count. The next window starts with the
ordinary records, so another expense cannot take that space.

### Keeping a question and its reply together

A short excerpt can leave out the answer to the leading question. To
restore it, the gateway requires two terms from that user message and
another term from its reply in the same sentence of the current request.
A later note in the user message can already name the missing detail.
In that case the opening must still match the request. A phrase from
the note must appear in that same request sentence and in an answer
sentence with additional content. Fragments spanning the Chinese
possessive particle do not establish a match on their own.

A term shared by at least half of two or more other conversations cannot
supply the missing detail. The gateway samples at most one verified
user-bearing segment per other conversation among the first eight ranks.
Advice, quantity and explicit reply questions retain their own rules.

The leading segment must have a positive source revision, verified role
offsets, contiguous alternating messages and no separate speaker map.
Every user turn in it must already be visible. Typed roles come from the
indexed conversation. Quoted role labels cannot extend the segment.
Reindex older segments to supply missing reply offsets.

For a single exchange, the gateway can restore the whole segment,
including a visible follow-up. In a longer dialogue it quotes only the
first assistant turn between the original user messages. To share a date
label, the question and reply must have the same recorded clock and
offset, or both must lack a message clock. An undated follow-up retains
its own unknown date. The excerpt lists all displayed positions in
`excerpt_sequences`, including the reply.

The exchange must fit its half-window allowance. Previously selected
full records from other conversations, user messages and reading
guidance must still fit the entire window. The gateway checks the
completed view separately at each expansion so it cannot change which
unrelated replies fit. It retains the last verified view until the
larger window can show that exchange.

### Overlap between whole segments

When a split repeats messages, the indexer records the same boundary in
`overlap_suffix` on the earlier segment and `overlap_prefix` on the later one.
The boundary contains the first and last repeated sequence numbers, the
next original sequence and the UTF-8 length of the repeated text, including
its role prefixes. Empty messages can leave gaps in the sequence numbers.

Both prompt formats show the repeated messages once when the preceding
segment is also displayed and both boundaries match. The renderer checks
source scope, revision, adjacent segment indices, content hashes, exact bytes,
speaker numbers and timestamps. It starts the second header at its first new
message. If either segment is missing or any check fails, the selected text
remains complete. Identical words recorded at other positions remain distinct.
The prompt budget counts the displayed text. Retrieval, citations and returned
whole records retain both original segments.

### Expanding the context

For requests above the standard 2,048 estimated tokens, the gateway first
packs that standard window when the pool contains a quotable source. It then
doubles the allowance up to the requested limit. For example, a 10,000-token
request passes through 2,048, 4,096 and 8,192. The final partial step uses the
remaining allowance. Smaller requests use their own limit directly.

At each step, the gateway keeps the whole records already selected. A full
exchange can replace an excerpt when it preserves the source scope, sequence,
exact user text, speaker and any recorded message time including its UTC
offset. If the original message only had a session clock, the replacement
must keep that clock and offset. A more precise message time can refine
it on the same local day with the same offset. An undated excerpt can
gain a date. These checks also apply to overlapping excerpts and to the
record creation time used in the absence of a session timestamp.
The gateway checks the full exchange first so an exact fit does
not pay twice for a quotation. When a choice or a dated report changes
the allocation, the gateway also checks whether the original messages
would fit. It accounts for both the bytes and words replaced. A shorter
choice cannot give an unrelated reply priority over those messages.
If the first allocation fails, the gateway reserves space for retained
turns and tries again locally. Every retained position must still be
visible within both limits. If neither allocation fits, the gateway keeps
the existing window.

When at least 3,072 estimated tokens remain unused after an expansion, the
gateway can complete partially quoted group conversations. It considers only
segments with two different speakers already quoted from that segment. Every
message must be an attributed user turn, the verified spans must account for
the entire text, and the source must have a generation and a positive revision.
Overlapping hydrated turns prevent an upgrade. The gateway can promote at most
eight such segments across all steps, in candidate order. The same retention
checks and total budget apply. The supplementary text still has a 12 KiB limit
when whole records are present.

This guarantee applies to completed doubling steps for identical ranked
inputs. Two arbitrary limits between the same steps may use the remaining
space differently. The gateway reads the sources once per hydration phase.
Verification, timestamps and term hits are reused within this request only.
Term frequencies and ranking reflect the turns eligible at each step. The
gateway creates excerpt views only for the final selection.

### Choosing excerpts

When primary records are present, supplementary messages use at most 12 KiB
of the remaining budget, including formatting. Selection combines segment rank,
calendar matches and query terms in the user's own words. Each query term
counts once per message. Terms shared by many candidates carry less weight.
Only matches for the current question are indexed in this step.

For two adjacent user messages with different recorded speakers, the gateway
gives extra weight to query words that appear in fewer than a quarter of the
eligible messages. Each side can also receive half of its strongest immediate
neighbor's direct weight. This helps retain a short answer to a specific
question. Support stops at a sequence gap or a source boundary. Without a
known revision both messages must come from the same segment. Speaker labels
come from structured message sources. Text that looks like a name or role
cannot supply a missing speaker.

The first eligible user turn up to four message positions ahead can support
an earlier statement from the same source. If it is within two positions, its
direct score can also raise the earlier statement's rank. Support never
propagates beyond that pair. Shared distinctive terms, high-ranked positions
from the same conversation and first-person descriptions of past activity
can favor a supporting statement. An identical quoted title in a date match
can also link statements within the same authorized generation and partition.
These signals do not establish identity, authorship or a shared event.

The strongest match gets first use of the entire excerpt budget. If it fits,
the gateway reserves up to one third of the original space for supporting
context and fills the rest in rank order. The reserve first protects the next
ranked turn if it is short, then considers two short conversation openings,
one statement with source support and up to two more high-scoring statements.
Any space left goes to additional openings and then back to ordinary rank order.
If the first match is too large, all remaining turns compete in rank order.

A short turn must fit one quarter of the reserve in both bytes and words.
Opening promotion requires at least half the eligible turns to meet that test.
Each source has one opening, the earliest eligible user turn among the verified
primary and candidate records. An opening already present in a primary record
is never repeated. Earlier positions take precedence, with relevance breaking
ties. Supporting statements must fit the reserve including their formatting.

For a calculation, the unit requested in the question guides the choice
between counting items and adding measurements. “Number of hours” and
“how many US dollars” request a sum. “Number of orders paid in dollars”
and “how many dollar bills” count individual items. This choice supplies
reading guidance only. It cannot establish a payment or its owner.

When the question asks for a count, sum or comparison, the strongest
remaining report gets the first chance to fit. The two reports may fit
individually but exceed the word or byte limit together. The second
position can favor a concrete first-person report from a conversation
that has no selected excerpt or verified primary turn yet.
The report needs a matching term of at least two characters outside the
question's recognized dates and periods, or two distinct high-ranking
positions in that conversation. A date can still influence ordinary ranking.
Repeated copies of the same position count once.
This preference uses the existing reserve and leaves the ranked prefix
intact. Different conversations can still describe the same event.

Long statements may not fit a supporting slot. For calculations, up to two
early statements per corroborated conversation can compete directly for
excerpt space when they report a quantity or describe a dated event.
An explicit measurement can also match the requested dimension, such as
weight, distance, volume, duration or age. Elapsed years and calendar years
alone cannot stand in for an age. A bare number receives no unit match.
If all these statements already fit, selection keeps the original order.
Otherwise the gateway tries to fit more of them within the same limits.
It only adopts the change when it adds a statement without losing one of
the initially selected event statements. This uses the same verified spans
and source labels. These priorities do not propagate to adjacent questions.
A measurement promotion reconsiders the selected positions and qualifying
reports without drawing additional unrelated excerpts.

One long account can cover several missing details. For a quantity
question outside a specific period or spending topic, the gateway checks
the first two pages of ranked matches for an additional activity report.
The report must share a query term with an already selected personal
statement in the same source revision. It must also add at least two
subject terms to the selected excerpts. Only general requests with at
most one matching term each may give up space. The gain in distinct terms
must exceed the terms at risk, and all protected positions must still fit.
The gateway leaves named speakers, prices, explicit quantities and the
leading match in place. When widening, it first tries to restore both
sets of messages. Until they fit, it can add only positions from the
ordinary wider selection. This avoids spending the difference on an
unrelated request or payment.

When at least 512 words of excerpt allowance are available and a single
conversation occupies three or more user slots, the gateway checks whether
redundant third-and-later follow-up questions are crowding out structural
anchors of multi-turn conversations. Every conversation with at most two
selected turns stays locked, as do at least two highest-priority turns of
each longer conversation, the leading match, earlier required positions,
covered query terms, declarative statements, and any question carrying a
date, number, price, personal possession, constraint or habitual choice.
Yielded space can recover at most two missing initial-segment openings of
conversations already represented by three or more turns, or one omitted
internal declarative statement bridging a short gap inside a four-turn
conversation, without drawing unrelated candidates into the window.

For rates, inventories, differences and elapsed time, the gateway can
retrieve several related statements while keeping the general reading
instructions. A corroborated opening can describe a current state. For
inventory, a first-person follow-up or a counted possession matching the
requested subject can compete for one additional slot. An opening such as
“Could you help me store my 12 cameras?” can displace a generic request.
A direct count, earlier window or strongest match stays protected. A
number in an unrelated clause does not confer that priority. The source
keeps its exact wording, including any uncertainty.

After the window reaches its budget, the gateway checks for up to two
additional counts of the same subject in English or Chinese. The number
and subject must occur together in a first-person statement. An opening
needs independent support in another conversation. A later statement
can refer to an earlier mention in the same revision. Recognized
hypotheticals, pending orders, denials and subsequent corrections do
not earn priority. A supported count may replace a general lookup or
an unrelated request for an explanation. This exchange protects the
leading match, other user statements and specific constraints.

When an ordinary expansion would drop a previously selected count, the
gateway first checks whether it can keep the earlier excerpts alongside
the wider set of full records. It fills remaining space only from the
positions selected by ordinary expansion. Dates and quantities take
priority over restoring general questions. The original dates, speaker
labels and sequence numbers still count toward both budget limits.

For an English question about a group such as “wooden objects”, a count
of a more specific item can qualify through two distinct user messages
in the same conversation revision. One visible statement must contain
the group phrase. Another must mention the group noun alongside the
same qualified item in the user's possession. A shared adjective alone
is insufficient. The gateway quotes the original count and leaves
classification, deduplication and arithmetic to the reader.

For a question about spending, a first-person statement with an explicit
price or waiver can receive extra weight within this allowance. It needs
a topic match beyond the payment and date wording, or two distinct
high-ranking positions from its conversation. For each matching topic
term, the eligible receipts covering the most topic terms keep the extra
weight. For example, a question about train tickets and lodging can favor
a train ticket receipt over a generic ticket receipt while still rewarding
a lodging receipt. A shorter description also qualifies when one of its
matched terms occurs on fewer receipts than another. This can retain a
reference to train tickets even if a qualifier such as "weekend" is
missing. The reader still needs evidence for that qualifier. Ties and
independently supported paraphrases remain eligible. Direct topic matches
can also compete for the main excerpt budget. The matcher skips named
speakers and quoted speech. A conditional question does not invalidate a
separate payment statement. An invoice number or date alone conveys no price.

For personal spending, two separate matching payments can justify omitting
an isolated hypothetical or a third party's simple report of their own
payment. Check who the question mentions and what the quotation says.
“I've just paid” and “我刚付了” can introduce an independent payment.
Read the whole statement for references to a joint expense, a second
clause or a later adjustment. A comma between digits can be part of
the number. Keep the quotation if it mentions the addressee, adds
a qualification or describes a shared charge.
For example, “my neighbor” can identify the payer. A person saying
“you paid” may be confirming the user's receipt. Preserve reports for
joint subjects even when their names differ. A possessive such as “我的”
can refer to a person or to a purchase. Before omitting a quotation, check
that the following Chinese term appears both in the report and on receipts
from different conversations. These checks only protect evidence.
A retained quotation
cannot corroborate other receipts or establish who owes the money. A weaker
item match with an explicit competing qualifier can also be omitted when
another receipt covers the subject more precisely. A bare category, a short
follow-up supported by its conversation or a mixed statement remains eligible.
When a spending question omits the category, the same subject must appear
on payments in two separate conversations. Two conversations must also pair
that subject directly with the same category in unquoted statements.
Only then may an isolated charge for a different item in that category
be omitted. Any local subject match protects the charge in this case.

For two requested items, a distinct payment on each side can support a
more specific match. A generic receipt alone cannot confirm either item.
If a retrospective question leaves the payer open, third-party quotations
remain eligible. A standalone hypothetical question needs two independent
payments on topic before it can be omitted. For actual charges, require an
explicit competing item in the requested category and more precise receipts
from independent conversations. Generic time, location and usage modifiers
alone do not identify another item.
In unspaced Chinese text, a single common character cannot identify the
subject. A three-character category requires both adjacent pairs in the
query and a qualifier of at least two characters. Apply the same check
before omitting a complete exchange or an excerpt.
Preserve names that appear beside a conjunction. If two independently paid
items share a category, one matching character pair across the boundary
between the item and the category can be incidental. The category still
needs a more specific receipt. Preserve the overlap when a requested item
has no independent support. Competing charges cannot provide that support
for themselves or for each other.

During injection, one request may reuse the matched terms and payment cues
of its verified user messages for the same subject. Recheck the visible
positions, revisions and independent support for each window. Rebuilding a
fixed selection still accounts for overlaps and earlier positions but skips
analysis of messages it cannot display. No observation survives the request.

Forecasts, mixed statements and dated conditions remain eligible.

When the full first page fits, check whether there is also room for the
supported receipts. Include the reading instruction, excerpt header,
conversation labels, timestamps, roles and message positions in the byte
and word limits. Release just the estimated shortfall when possible.
On expansion, keep the prior allowance. If the same source has other user
messages, reserve room for context such as a later correction.

For a personal expense over a period, an isolated filing note can lose its
supplemental slot if every number describes documents or files and its
source has no link to the subject. Two visible payments from different
conversations must share a requested term. Protect the first two pages of
ranked candidates, earlier visible positions, named speakers, other turns
in the same source, uncertain units and substantive replies. The space
stays reserved. Only the prompt and its source views change.

For frequency, require direct reports in two conversations about the
same specific activity. A payment alone cannot establish attendance.
For example, two reports about taking classes can displace a repeated
request to look up a schedule. Keep the first request for each matching
term and the questions in the reporting conversations. Check the object,
the local reporting period and the source revision before trading space.
Two accounts may describe the same event. The reader resolves duplicates.

For duration, require explicit measurements from separate conversations.
In both cases an isolated example price can yield to relevant evidence.
The gateway checks the proposed omission against both the candidates and
the actual selection before removing an entire exchange. Only a verified
first segment consisting of one user message and a routine acknowledgment
or filing instruction is eligible. Match short acknowledgments such as
“Got it” or “好的” as a complete reply. A shared word or character in
that reply alone does not identify a topic. Preserve a reply containing a second
price, an adjustment, a transfer, a date or other substantive information.
A duplicate node ID or a discrepancy in the source, record revision,
content, message boundaries, timestamps or speaker labels prevents that
record from supplying confirmation. Reply recall bypasses this omission.

Reclaimed excerpt space goes only to supported charges or activities.
Removing a whole exchange keeps the other selected quotes fixed. A larger
window accounts for withheld positions before considering new excerpts.
Only visible positions appear in the final source views. Search results
and stored history stay intact.

For a new recommendation, one opening slot can instead carry a short
first-person preference or limit. The statement needs a topic match or
two different high-ranking positions from the same conversation. Quoted
speech, hypothetical examples and separately identified speakers do not
receive this preference. The original message remains attributable to its
source. This step neither writes a profile nor decides whether a past
constraint still applies.

A choice or repeated habit can also depend on the previous user statement.
One assertion in that statement must match at least two topic terms. The
gateway can keep the two user messages together when a single verified
assistant message connects them. This check rejects named speakers and
verifies every intervening segment, including matching overlap bytes,
roles, sequence positions, attribution and clocks. When the messages are
split, the earlier statement must already be visible. A path starting from
an excerpt also requires active public segments with canonical identifiers.
Selection retains the top match, protected evidence and earlier windows.
Expansion tries the original positions and budget first, keeping the new
selection only when the earlier visible messages still fit.

For an advice request the gateway may read **one** missing successor by
its exact node ID. It inspects at most four times the requested result
count in the ranked pool. A unique strongest matching assertion must
precede a recorded reply at a segment boundary. Ties, an existing successor
or a full candidate budget prevent the read. The lookup uses the authorized
user and generation. The returned segment must be active, public, in the
same workspace, conversation and revision, with the same recorded reply
and one following user choice. It can supply supplemental evidence only.
The lookup does not change ordinary search, request an embedding or call a
model. Older segments without role positions cannot supply this proof.

### Source and question dates

The question uses the local date of the last nonempty user message's RFC 3339
`source.occurred_at`, or the engine clock in UTC when the timestamp is absent
or invalid. Callers of `pack_supplemental_turns` supply that question date.
Each excerpt resolves its own relative dates against its local recording date.
Matching dates add weight without changing search filters. Undated sources
receive no calendar bonus.

The matcher recognizes ISO dates and common English and Chinese expressions
for relative days, weeks and weekdays. In English, “last Friday” uses the
nearest preceding Friday. In Chinese, “上周五” uses Friday of the previous
calendar week. References in whole weeks allow three days of rounding.
A single period can favor reports recorded in that interval. “Last month”
and “上个月” use the preceding calendar month. “In the last month” and
“过去一个月” use a rolling interval ending on the question date. Rolling
month and year offsets clip to the last valid day. Calendar weeks start on
Monday. Current periods end on the question date. Both endpoints are
inclusive. Multiple periods or conflicting time references suppress the
computed window. A recording date alone cannot establish when an event
took place.

“Since the start of the year”, “month-to-date” and “本周一以来” use
the corresponding calendar boundary through the local question date.
The time phrase is excluded when identifying the subject of a total.
A fiscal year or a second conflicting period prevents this interpretation.
For monetary questions, if every known recording date is in the same
current calendar period, a number receives no extra weight for that
shared recording date. Explicit event dates remain available.
For a request about personal spending, an unrelated price target can
keep its ordinary report weight without the numerical bonus. A payment,
a refund, a recorded speaker or a direct subject match in the source
protects the original weight.

“This month”, “current month” and “这个月” start on the first local day of
the month and end on the question date. A narrower phrase such as “这个月底”
does not select the whole month. For a single unambiguous range, the
gateway can fill gaps in the displayed timeline using up to eight equal
intervals. It takes at most one additional original report per missing
interval. An explicit date and the topic must occur in the same affirmative
user statement. Future, rounded, inconsistent and invalid dates cannot
qualify. A date in a separate question cannot date a report.

Only simple help requests can give up space for this operation. For example,
“Can you help print eleven flyers?” can yield to an account of an event in
a missing interval. “Can you help sort the photos from last Friday?” carries
a date and keeps its place. A description of something the user owns or a
personal constraint also protects a request. When choosing between an opening
request and an inventory detail, the gateway also protects a count attached
to an item, such as “12 notebooks”. A reference like “drawer 12” alone
does not reserve that space. Keeping a question does not establish that a
proposed event occurred.

Existing claims and earlier required excerpts stay visible. This operation
does not apply to preference or calculation selections. The range guides
coverage, so other dates may still appear. Neither interval membership nor
the number of reports determines the number of events.

After evidence selection, the calculation guidance also recognizes completed
periods and explicitly inclusive days. For example, on March 1, 2024 the
previous calendar month runs from February 1 through 29, while the last
seven days including today run from February 24 through March 1. These
refinements do not filter or rescore reports. The reader resolves relative
dates against each report and uses the event date for the calculation.

Admitted segments are presented chronologically. Excerpts are grouped by
conversation and recording time, then restored to source order within the
group. Gaps and omitted replies preserve the original message positions.
Conversation labels such as `C2` are local to the request. A supplied speaker
identifier becomes a conversation-local ordinal such as `C2-P1`, consistent
across overlapping segments. Label assignment, deduplication and neighbor
support respect the user, workspace, partition, generation, conversation and
source revision. The renderer does not infer speaker identity.

A structured RFC 3339 message timestamp retains its original offset and local
weekday. Undated messages use the session start when available, then the
recording timestamp. An unknown source date is marked explicitly. A fact's
validity interval, event time annotation and inferred status are shown separately
when available. Hydrated source turns must match the requested conversation
and sequence radius. A conversation with ambiguous source scopes is skipped
during hydration.

Reading guidance fits within the same budget and yields to the last available
piece of evidence. It asks the reader to treat memories as evidence, verify
speakers and premises, separate plans from events and use applicable updates.
For a recognized calculation, the gateway specializes its own guidance
after allocating the evidence. The replacement fits the same byte and word
allowance. Quoted text is never searched or edited to insert instructions.
Counts use distinct instances of the requested unit. Missing records alone
cannot establish a count of zero. Measured quantities such as distances can
require a sum even when the question begins with “how many”. The reader
should distinguish personal contributions from group totals, report both
when the scope is unclear and avoid double counting subtotals. Comparisons
use subtotals by group. Recognized requests for elapsed time, rates,
inventory, current balances and differences keep the general instructions.

The reader matches reports by actor, event and date, keeping one corrected
copy of a repeated report. Equal values can describe different events, and
one event can account for several requested units. Explicit personal or
whole-group questions select the corresponding scope. Net spending uses
realized refunds. For a comparison the reader combines the distinct entries
of each group before ranking them and checking ties. It shows the arithmetic
and how uncertain dates or overlapping amounts affect the result. The
gateway does not generate transactions or infer that every mention is a new
event. New advice can draw on recorded preferences without claiming a prior
recommendation.

### Checking a cross-session calculation

The [offline event reader](../../apps/server/tests/eval/README.md#source-bound-event-reading)
uses the gateway's question classification and reporting calendar. Its
caller supplies an already authorized, immutable context and the user-turn
spans from that rendering. An embedded role name or conversation label
inside a message cannot add a source. Report times stay attached to the
original turns. The model supplies event dates independently.

The model decides who acted, what happened, which reports describe one
event, which quantities share a unit and which cases remain uncertain.
Rust checks quoted spans and correction order, compares reported intervals
with the question window, then calculates the selected amounts. A valid
quote establishes its location. It cannot establish a person's involvement,
prove that two accounts describe different events or detect every omission.

For a sum or count with an exact base and optional events, the offline
report bounds the total after netting changes under the same condition.
For a comparison it bounds the difference between groups, so shared
conditions affect both sides together. A lead must stay positive. Every
group in a tie must move by the same amount under each condition.
The highest and lowest groups can be certified independently without
enumerating combinations. Some combinations may be impossible in practice.
The bounds establish neither compatibility nor occurrence. Missing bases,
unknown amounts, estimates and minimums preclude this calculation.

These decisions belong to a single evaluation request. They never become
stored facts, affect retrieval, grant access or change the gateway's client
protocol.

## Local encoder service

The pure-Rust `memstation-extractor` crate (running in-process or standalone via `memstation extractor`) implements the version-1 authenticated
`POST /extract` (source extraction and routing) and `POST /entities`
(query spans only) contracts using ONNX Runtime (`ort`) with GLiNER ONNX models — zero Python required. Query extraction skips the semantic-routing
classifier. MemStation owns validation,
authorization, promotion, persistence and task scheduling. It serializes inference
through a bounded FIFO (`InferenceGate`) and rejects queue overflow or expired waits, keeping
worker retry/backpressure explicit. Queries require `X-Memstation-Timeout-Ms`
with the caller's remaining timeout (1–5,000 ms). Their queue wait is limited to
half that budget and at most 100 ms; the server still enforces the total deadline. Its bind
address defaults to loopback. It does not log source text or credentials.

Run the standalone extractor server with the unified `memstation` binary:

```sh
bash scripts/dev/local/run-extractor.sh
# Or directly:
memstation extractor \
  --host 127.0.0.1 --port 8092 \
  --token "$MEMSTATION_EXTRACTOR_TOKEN" \
  --model "$MEMSTATION_EXTRACTOR_MODEL" \
  --revision "$MEMSTATION_EXTRACTOR_REVISION" \
  --splitter char
```

Environment variables for `memstation extractor`:

| Variable | Meaning |
| --- | --- |
| `MEMSTATION_EXTRACTOR_MODEL` | Configured GLiNER ONNX model reference (Hugging Face repo ID or local directory); no runtime model is hardcoded |
| `MEMSTATION_EXTRACTOR_REVISION` | Immutable 40-character HF commit SHA for GLiNER |
| `MEMSTATION_EXTRACTOR_SPLITTER` | `char` or `whitespace`; must match the server policy |
| `MEMSTATION_EXTRACTOR_TOKEN` | Shared service credential |
| `MEMSTATION_EXTRACTOR_HOST` / `PORT` | Defaults `127.0.0.1` / `8092` |
| `MEMSTATION_EXTRACTOR_MODEL_PATH` | Optional local directory containing pinned ONNX weights and tokenizer |

GLiNER runs via `ort` (ONNX Runtime) and a pinned Hugging Face snapshot or verified local directory. Legacy Linux-only PaddleNLP UIE is no longer supported. Review each selected weight's license independently from the library license.

For the Rust server (`memstation serve` / `worker`), set:

| Variable | Default / requirement |
| --- | --- |
| `MEMSTATION_MEMORY_PROCESSING_STRATEGY` | `generative` |
| `MEMSTATION_MEMORY_PROCESSING_ENTITY_RECALL_TIMEOUT_MS` | `200`; query extraction plus indexed lookup/posting budget, maximum `5000` |
| `MEMSTATION_MEMORY_PROCESSING_ENDPOINT` | Required encoder base URL for all processing strategies |
| `MEMSTATION_MEMORY_PROCESSING_TOKEN` | Required; same credential as the encoder |
| `MEMSTATION_MEMORY_PROCESSING_MODEL` | Required; matches the encoder |
| `MEMSTATION_MEMORY_PROCESSING_REVISION` | Required; matches pinned weights |
| `MEMSTATION_MEMORY_PROCESSING_SPLITTER` | `char` |
| `MEMSTATION_MEMORY_PROCESSING_THRESHOLD` | `0.75` |
| `MEMSTATION_MEMORY_PROCESSING_AUDIT_RATE` | `0.1` |
| `MEMSTATION_MEMORY_PROCESSING_MAX_SEMANTIC_BYTES` | `131072` source-text bytes |

Model/splitter support does not establish language quality. In particular, test
Chinese variants, negation, quoted authors, plans and later corrections before
selecting a default. Missing media cannot become text-derived visual facts.

Entity-assisted query retrieval is a mandatory part of every ingestion strategy.
See [entity recall](entity-recall.md) for configuration, bounds and diagnostics.

The local encoder runs one inference at a time. Valid source requests can wait
in FIFO order for up to 10 seconds, with at most eight waiting requests. This
absorbs ordinary worker contention without increasing model calls or weakening
source-span validation. Overflow or queue expiry returns `503 busy` with
`Retry-After: 1`; the worker retains its bounded retry/failure contract. Query
entity requests do not wait behind source jobs and keep their short caller
deadline. Invalid requests are rejected before queue admission. HTTP rejection
status codes are retained in server task errors; response bodies, source text and
credentials are never included in those errors. Queueing does not guarantee
completion under sustained overload or a failed encoder.

## Usage panel and API

Open a workspace and select **Usage**. The SSR/BFF page shows UTC date filters,
stage, strategy, model, provider outcome, daily tokens, stage mean duration,
job-retry call counts and paginated call records. Audience partitions retain the
same scoped authorization checks as individual ledger reads.

`GET /api/v1/usage/summary` and
`GET /api/admin/workspaces/{workspace}/lifecycle/usage/summary` accept RFC3339
`since`/`until` (half-open interval), `stage`, `strategy`, `status`, and `model`.
The report defaults to the last 30 days and accepts at most 366 days. The
corresponding `/usage` list accepts the same filters plus `after`/`limit`.
Reports aggregate the whole interval, never just the visible page. `usage.read`
is required; private calls are visible only when the caller can read all of their
participating partitions.

GraphQL exposes `memoryUsageReport` and filtered `memoryBackgroundUsage` under
`WorkspaceScope`. gRPC `AIUsageRequest` carries the same filters; set
`include_report=true` to return the aggregate report with the records. Both data
and administrative transports share the same service.

The ledger now covers direct summary/analysis/scoring/evidence generation,
embedding and rerank calls, broker calls, and local extraction. Each provider
adapter invocation has its own record, including output-truncation retries.
Provider/SDK-internal network attempts are not claimed as separately observed.
Job attempt numbers identify requests from retried tasks. A `complete` provider
outcome means a response was returned, not that downstream memory validation
succeeded. Use job status for processing failures.

Tokens come from returned usage, never token limits or request-length estimates.
Absent/zero-only usage is conservatively unreported. Local encoders have no
generation-token billing. Costs are only reported upstream charges, summed as
exact decimals per currency; missing prices remain unpriced. Direct calls do not
receive invented API prices. Broker amounts remain references, never additional
charges in MemStation's token-usage billing. Host amortization, storage and
downstream reader spend are not inferred from this panel.

The versioned migration `202610270001_memory_processing_usage.sql` adds ledger
stage, strategy, duration and usage-known fields. Existing historical rows retain
unrecorded strategy/stage metadata; positive recorded token counts are marked known,
without inventing missing usage, strategy or historical prices.

## Dependencies and validation boundaries

The extractor crate runs on Rust `ort` (`2.0.0-rc.15`, targeting ONNX Runtime 1.31) and `tokenizers` (`0.23.2`), pinned in `apps/server/Cargo.lock`, with zero Python runtime dependencies.

The automated contract/provenance tests use deterministic ONNX fixtures, not model
quality claims. Model selection, router calibration,
joint summary/extraction and reader-cost ablations remain manual paired
experiments, outside default CI/nightly benchmark gates. Do not infer achieved
cost savings or corpus quality from a transport smoke test.

The memory preview uses the same deployment processing policy, including the hybrid
semantic budget. Lightweight preview emits only source mentions; it does not call
the generative pipeline. Preview calls are recorded with a `preview.` stage prefix.
