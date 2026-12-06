# ADR-041: Usage is reported in tokens, not cost

**Date:** 2026-12-06
**Status:** Accepted
**Tracks:** Vikunja project 30, task [#1729](https://vikunja.wint3rmute.com/tasks/1729)
**Relates to:** ADR-002 (compaction), ADR-006 (observability), ADR-036 (one-shot
sessions and JSON result)
**Supersedes:** the `usage` row of ADR-036's result-document table

## Context

The one-shot result document and the `agent_runs` analytics table both reported
a `cost_usd` field. A caller measuring whether an agent did the same work for
less read that field and summed it.

No provider measures cost.

- `providers/openrouter.rs` reads `usage.cost` from the response. Only
  OpenRouter.ai places cost in a stream frame, and the agent loop always
  streams — it calls `provider.stream()` and never `complete()`. An
  OpenAI-compatible gateway carries billing fields only on a buffered
  response, so this path reports `0.0` for every such endpoint.
- `providers/anthropic.rs` computes cost from a compiled-in `pricing_for()`
  whose fallback is an `else` branch. Any model that is not `claude-haiku-4*`
  or `claude-sonnet-4*` is priced at Opus 4.x rates, with no unknown-model
  signal. A `claude-opus-5.5` run was billed at Opus 4.x prices.
- `providers/openai.rs` knows one model and returns zero rates for everything
  else. It logs `unknown_model_pricing` at debug level.

So the reported figure was either structurally zero, or derived from hardcoded
prices that drift as vendors change them. Both also conflict with this
repository's rule that tunable values do not live in operational code.

A zero or a stale price is indistinguishable from a measurement. A caller
cannot tell a free request from an unpriced model, and a benchmark built on the
field compares nothing.

## Decision

### D1 — The measured unit is the token

Usage is reported in tokens. The one-shot result document and the `agent_runs`
table carry `input_tokens`, `output_tokens`, `reasoning_output_tokens`,
`thinking_bytes`, `cache_read_tokens` and `cache_write_tokens`, and no cost
field. Token counts come from the provider's own usage block; nothing is
derived from a price.

### D2 — `cost_usd` is removed, not nulled

The field leaves the result document and the column is dropped from
`agent_runs`. A field that is always null is still a field a caller reads and
reasons about, and keeping it would invite the same comparison later. Removing
it states that this runtime does not report cost.

This is a breaking change to ADR-036's documented caller contract. The
migration is idempotent: `ALTER TABLE agent_runs DROP COLUMN cost_usd`,
tolerating `no such column`. It is required rather than optional, because the
pre-ADR-041 table declared `cost_usd REAL NOT NULL` with no default, so a run
could not be recorded against an unmigrated database once the writer stopped
supplying the value. Historical values are discarded; they were products of
the price tables above.

### D3 — `input_tokens` excludes cache reads

`input_tokens` is the non-cached prompt tokens. The OpenAI and Anthropic
dialects both report a prompt total that already includes the cached portion,
and the adapters subtract the cache details out, preserving

```
input_tokens + cache_read_tokens + cache_write_tokens == provider prompt total
```

This was true before this ADR but undocumented, which left a caller free to
double count. It is now part of the contract.

### D4 — Scope is the two measured surfaces

This ADR governs the one-shot result document and the SQLite analytics. It does
not change:

- the Langfuse `cost_details` span attribute of ADR-006, which is an optional,
  off-by-default trace view rather than a measurement of record;
- the `/usage` displays in chat, the TUI and ACP;
- `providers::Cost` and the per-provider price functions that feed them.

Those keep whatever fidelity they had. The inaccuracy described in Context
still exists there and is not relied upon for measurement.

## Consequences

A caller that read `usage.cost_usd` must stop. Konzern is the known consumer;
its reader pulls five usage fields and needs updating alongside this change.

Cost per run is no longer answerable from daimonos. Where a dollar figure is
genuinely needed, the honest source is the provider's own billing record — for
example reconciling a request id against a gateway's usage API — not a number
this runtime computes. That is deliberately out of scope here.

Cache effectiveness remains measurable, because `cache_read_tokens` is
provider-reported rather than derived.

## Alternatives considered

**Keep the field and emit null when unreported.** Rejected per D2: it preserves
the invitation to compare costs and leaves callers branching on a field that
never carries a value.

**Reconcile cost from the provider's usage API after each run.** A real option
for measured cost, and the path a gateway's own documentation prescribes. It is
provider-specific work with its own failure modes and is not needed for a
token-based comparison, so it is not bundled into this removal.

**Move the price tables into configuration.** This would satisfy the
no-hardcoded-values rule but not the accuracy problem: a locally configured
price is still an assumption, and a stale one silently produces confident
wrong numbers.
