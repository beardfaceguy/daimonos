# ADR-041: Usage is reported in tokens, not cost

**Date:** 2026-12-06
**Status:** Accepted
**Tracks:** Vikunja project 30, task [#1729](https://vikunja.wint3rmute.com/tasks/1729)
**Relates to:** ADR-002 (compaction), ADR-006 (observability), ADR-036 (one-shot
sessions and JSON result)
**Supersedes:** the `usage` row of ADR-036's result-document table

## Context

Daimonos reported a monetary cost for token usage on every surface that
reported usage at all: the one-shot result document, the `agent_runs` analytics
table, the session wire protocol consumed by the TUI and the Android client,
the Langfuse trace, the `/usage` displays, the structured token log, and the
benchmark harness — which also used it as a *budget guard* that could abort a
run.

No provider measures cost.

- `providers/openrouter.rs` read `usage.cost` from the response. Only
  OpenRouter.ai places cost in a stream frame, and the agent loop always
  streams — it calls `provider.stream()` and never `complete()`. An
  OpenAI-compatible gateway carries billing fields only on a buffered
  response, so this path reported `0.0` for every such endpoint.
- `providers/anthropic.rs` computed cost from a compiled-in `pricing_for()`
  whose fallback was an `else` branch. Any model that was not
  `claude-haiku-4*` or `claude-sonnet-4*` was priced at Opus 4.x rates, with no
  unknown-model signal. A `claude-opus-5.5` run was billed at Opus 4.x prices.
- `providers/openai.rs` knew one model and returned zero rates for everything
  else. It logged `unknown_model_pricing` at debug level.

So the reported figure was either structurally zero, or derived from hardcoded
prices that drift as vendors change them. Both also conflict with this
repository's rule that tunable values do not live in operational code.

A zero or a stale price is indistinguishable from a measurement. A caller
cannot tell a free request from an unpriced model, and a benchmark built on the
field compares nothing.

Two consequences were worse than a misleading number:

- **The benchmark harness judged in dollars.** `benchmark_db.py` stored
  `cost_usd`, `analyze.py` printed a `$` column per model, and run comparisons
  reported cost deltas. The feed was `agent.rs`'s `token_log_line`, so the
  whole chain rested on the price tables above. Performance comparison is the
  reason this runtime records usage, and it was being done in a unit the
  runtime cannot measure.
- **`swebench` guarded spend on a fabricated number.** `max_instance_cost_usd`
  and `max_total_cost_usd` were control flow, not reporting. On a gateway that
  reports no cost the guard could never trip; on a mispriced model it tripped
  at the wrong threshold.

## Decision

### D1 — The measured unit is the token

Usage is reported in tokens, everywhere. The surfaces that report usage carry
`input_tokens`, `output_tokens`, `reasoning_output_tokens`, `thinking_bytes`,
`cache_read_tokens` and `cache_write_tokens`, and no cost field. Token counts
come from the provider's own usage block; nothing is derived from a price.

### D2 — Monetary cost is removed from all active code, not nulled

There is no `Cost` type, no price table, and no cost field on any wire
contract, log line, trace attribute, display, stored schema or benchmark
summary. A field that is always null is still a field a caller reads and
reasons about, and keeping it would invite the same comparison later. Removing
it states that this runtime does not report cost.

Concretely, this removes:

| Area | What goes |
|---|---|
| `providers/mod.rs` | the `Cost` struct and `Usage::cost` |
| `providers/anthropic.rs` | `pricing_for()` and its compiled-in rate table |
| `providers/openai.rs` | `pricing()` and the `unknown_model_pricing` log |
| `providers/openrouter.rs` | reading `usage.cost` from the response |
| `agent.rs` | cost accumulation in `accumulate_usage`, and `cost_usd` from `token_log_line` |
| `agent_cmd.rs` | `cost_usd` from the one-shot result document |
| `analytics.rs` | the `cost_usd` column of `agent_runs` |
| `observability.rs` | the Langfuse `cost_details` span attribute |
| `session_protocol.rs`, `session_core.rs`, `session_daemon.rs` | `cost_usd_micros`, `cumulative_cost_usd`, `usd_to_micros` |
| `tui/session.rs`, `acp_cmd.rs`, `chat_cmd.rs` | cost in the `/usage` and session displays |
| Android client | `cost_usd_micros` in the wire models |
| `benchmarks/` | `cost_usd` in the DB schema, extraction, analysis, summaries and lineage |
| `benchmarks/swebench/` | the `max_instance_cost_usd` / `max_total_cost_usd` guards |

**Breaking changes.** Three documented contracts change:

- ADR-036's result document loses `usage.cost_usd`. Konzern is the known
  consumer and must drop the field (Vikunja 1708).
- The session wire protocol loses `cost_usd_micros`. The TUI and the Android
  client are the known consumers and are updated here.
- Benchmark summaries and the benchmark database lose `cost_usd`. Historical
  result files under `benchmarks/results/` are left untouched as records of
  what was reported at the time; they are not read by active code.

The `agent_runs` migration is idempotent: `ALTER TABLE agent_runs DROP COLUMN
cost_usd`, tolerating `no such column`. It is required rather than optional,
because the pre-ADR-041 table declared `cost_usd REAL NOT NULL` with no
default, so a run could not be recorded against an unmigrated database once
the writer stopped supplying the value. Historical values are discarded; they
were products of the price tables above.

### D3 — `input_tokens` excludes cache reads

`input_tokens` is the non-cached prompt tokens. The OpenAI and Anthropic
dialects both report a prompt total that already includes the cached portion,
and the adapters subtract the cache details out, preserving

```
input_tokens + cache_read_tokens + cache_write_tokens == provider prompt total
```

This was true before this ADR but undocumented, which left a caller free to
double count. It is now part of the contract.

### D4 — A spend limit, if one is wanted, is a token limit

The `swebench` guards are removed rather than reimplemented. If a run needs a
ceiling, express it in tokens, which this runtime measures. A dollar ceiling
would require the reconciliation described below and is not a prerequisite for
comparing runs.

## Consequences

A caller that read a cost field must stop. The three affected contracts and
their known consumers are listed in D2.

Cost per run is no longer answerable from daimonos. Where a dollar figure is
genuinely needed, the honest source is the provider's own billing record — for
example reconciling a request id against a gateway's usage API — not a number
this runtime computes. That is deliberately out of scope here.

Cache effectiveness remains measurable, because `cache_read_tokens` is
provider-reported rather than derived.

Benchmark comparison is unaffected in substance: token counts, call counts and
wall time all remain, and they were already the only measured quantities in
those tables.

## Alternatives considered

**Keep the field and emit null when unreported.** Rejected per D2: it preserves
the invitation to compare costs and leaves callers branching on a field that
never carries a value.

**Remove cost only from the result document and the analytics table.** This was
the first scope of this ADR, on the reasoning that the other surfaces were
optional views rather than measurements of record. It does not survive
contact with the benchmark harness: the harness is the apparatus for judging
performance, it printed dollars, and it guarded spend on them. A narrower
removal leaves the misleading number exactly where comparisons are made.

**Reconcile cost from the provider's usage API after each run.** A real option
for measured cost, and the path a gateway's own documentation prescribes. It is
provider-specific work with its own failure modes and is not needed for a
token-based comparison, so it is not bundled into this removal.

**Move the price tables into configuration.** This would satisfy the
no-hardcoded-values rule but not the accuracy problem: a locally configured
price is still an assumption, and a stale one silently produces confident
wrong numbers.
