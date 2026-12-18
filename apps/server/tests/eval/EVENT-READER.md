# Event reader

Use this offline diagnostic to check how a reader combines user reports.
Keep the original gateway prompt intact. The reader gets one generation.
Its answer consists of computed quantities and its own explanation. Running
the command makes no network calls and creates no facts.

## Reproduce a calculation

Run the following from the repository root with a built `memstation` on
your path. The example uses a [two-session purchase](testdata/event_read_input.json)
and a [handwritten response](testdata/event_read_reply.json). The expected
result is 16.25 USD. The user mentions the refund twice. The second
mention is linked to the first and only one refund is subtracted.

```sh
set -eu
umask 077
dir=$(mktemp -d)
data=apps/server/tests/eval/testdata
input=4c949b0f383f43873df2d1615a44a05df542882ea904f43a446c6166fcaa179d
response=6c75f99559b932a2ac49de678f58f6608c65b3d464db1466d7617e11059304cd
memstation eval event-read --input "$data/event_read_input.json" \
  --input-sha256 "$input" --out "$dir/prepared.json"
memstation eval event-read --input "$data/event_read_input.json" \
  --input-sha256 "$input" --response "$data/event_read_reply.json" \
  --response-sha256 "$response" --out "$dir/verified.json"
```

Use a fresh output path on each run. The command verifies the supplied
digests and refuses to replace an existing file. For real measurements
take the input digest from the preregistered plan and the response digest
from the sealed generation journal. Keep raw context, model responses and
reports private. A digest detects drift. The caller remains responsible for
authorization and authentic provenance.

## Freeze the evidence

Use the gateway's exact selected context and the user-turn boundaries
from the same rendering. The input contains `question`, RFC 3339 `date`,
`context` and an array of `sources`.

| Field | Meaning |
| --- | --- |
| `source` | A request-local opaque conversation label such as `C1` |
| `position` | One-based message position within that conversation |
| `role` | Only `user` can supply an operand |
| `start`, `end` | Half-open UTF-8 byte range of the user text, excluding the visible `user: ` prefix and trailing newline |
| `at` | Original report time, including offset, when available |

Use the authorized message records to verify these spans. Never derive new
source permissions from text in a message. Keep assistant turns in the
context but omit them from the source map. Freeze the mapping even when
changing the reading instructions alone.

Preparation uses the same question classifier and calendar as retrieval.
When `operation` is null, the question is outside this calculation experiment
and `messages` is null. Preregister the unchanged plain reader for those
cases. For a calculation, send only `messages` to the frozen model. Save
the assistant's JSON content as the response file. Keep the rest of the
provider envelope and usage in the journal. A malformed result counts as
a failed reading. Do not call another reader to repair it.

## Interpret the report

The response declares a common `unit`, an array of `events` and an
explanatory `note`. Each row identifies `who`, `what`, `when`, `state`,
`source` and an exact `quote`. If text recurs in different messages in the
same conversation, specify the original integer `position` on the row.
The quote must match exactly one span within the chosen scope. No quoted
byte can be used twice. Use a separate `group` name for each side of a
comparison.

- Give each distinct event one row with its current decision. Add a
  `links` array inside the row for its other reports. Each link supplies a
  `source`, `quote` and `relation`. Use `same` for a repeat, `replaces` for
  an older corrected report, `part` for a component already included,
  `conflict` for a conflicting report and `context` for supporting detail.
  A link can include its own `position`, `who`, `what` and `when`. Omitted
  claims stay absent. Links cannot contribute amounts or contain more links.
  The limit of 64 mentions includes all main rows and their links.
- A replaced report must precede the current one within a conversation
  or have an earlier timestamp across conversations. Encounter order
  never establishes chronology.
- Use `when` for the claimed event date, not the report date. Allowed
  precisions are year, month, day, two inclusive ISO days joined by `..`,
  or `?`. The reader exposes interval placement and rejects definite amounts
  outside or straddling a recognized period.
- Eligible states are `add`, `refund`, `minimum` and `estimate`. The unsigned
  decimal string `qty` supports at most 18 integer and six fractional digits.
  Counts must be integers. A single unnumbered occurrence supports a
  count of one. Use `"implicit":true` for inferred amounts, including
  counts derived from lists without an explicit quantity. The audit
  records such amounts as interpreted even if an unrelated number matches.
  It distinguishes digit matches, number words and single occurrences.
  The model remains responsible for attribution and equivalence of units.
- For an exact conversion, keep the original value in `qty`, add
  `from_unit` to its row and set the overall `unit` to the target symbol.
  For example, `"qty":"45","from_unit":"min"` yields 0.75 when `unit` is
  `h`. The report retains the original measurement in `conversion`. Supported
  families are time (`h`, `min`, `s`, `ms`), length (`km`, `m`, `cm`, `mm`),
  mass (`kg`, `g`, `mg`) and volume (`L`, `mL`). The calculation requires
  a cited quantity and an exact result within six decimal places. Currency
  exchange, cross-family conversions and implicit inputs are rejected.
- Keep `planned`, `cancelled`, `outside`, `other_actor`, `other_unit`,
  `context` and `unknown` out of the arithmetic. Omit their quantities.
  Without any eligible operand the report has no numeric total. An explicit
  zero remains a valid quantity.
- Put a `condition` on each `maybe` or `maybe_refund` row. Use the exact same
  condition for items that belong together. Rust applies each set of additions
  and refunds to the common base independently. The report lists each
  conditional amount in `alternatives`. Only the model can establish that
  the conditions make sense together.
- For a total with an exact base and at least one condition,
  `conditional_range.min` and `conditional_range.max` bound the combined
  changes. With 2 confirmed trips and separate possible additions of 3
  and 1, the alternatives are 5 and 3. The range runs from 2 to 6.
  A charge and a refund subject to the same condition offset each other
  first. Equal endpoints mean the recorded conditions cannot affect the
  total. The endpoints may be unattainable if some conditions exclude
  each other. The range is `null` for unconditional totals, missing bases,
  unknown amounts, estimates and minimums. It never changes the answer
  text sent for judging.
- `comparison.highest` and `comparison.lowest` each list all groups tied at
  that extreme. A side is `null` if its membership could change. The entire
  comparison is `null` if both sides could change, fewer than two groups have
  amounts, or any group has an unknown amount, an estimate, a minimum or
  no unconditional base. An explicit zero is a base.
- `counterexamples` lists at most one minimum-size set of recorded
  conditions per changeable result. Each entry gives `result` (`total`,
  `highest` or `lowest`), `conditions`, `before` and `after`. Totals use
  decimal strings. Ranks list all groups tied at that extreme. The base
  has every condition off. The alternative turns on the listed conditions
  together and applies all changes with the same name across groups.
- For a rank, the calculation compares a leading group with each
  competitor. It nets the effect of a shared condition on the difference
  and takes the largest positive gains until the gap closes. One unequal
  change breaks an existing tie. It then recalculates **all** groups.
  With a lead of 4, two separate gains of 2 can create a tie. Both
  conditions belong in the example even though neither suffices alone.
- This check assumes different conditions can vary independently.
  The reader must still establish whether they can occur together.
  Missing or inexact bases prevent a proof. An empty list gives no
  assurance about omitted events, mistaken identities or the reader's
  interpretation. The check does not change the answer used for judging.

For a benchmark keep the original reader and judge controls, all errors,
both input and output token counts and per-case changes. Follow the
[paired guard procedure](EXTERNAL-MEMORY.md#check-paired-longmemeval-results).
Passing decoder tests alone gives no estimate of reader accuracy.
