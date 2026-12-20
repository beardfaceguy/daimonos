# Addendum to the 2026-12-16 Daimonos 0.2.1 handoff

Written 2026-12-17, for the agent working in `/home/beardface/lab/konzern`.
Companion to `2026-12-16-daimonos-0.2.1-for-konzern.md`, which was already
handed over and is **not** edited. Read that first; this only corrects and
extends it.

## What changed since it was written

Two things, and the second removes most of the original's urgency.

1. The Vikunja task behind its section 2, **#1727** ("openrouter provider
   reports zero token usage and zero cost"), has been verified and closed. It
   was a real defect and it is fixed in 0.2.1.
2. **Konzern no longer pins a Daimonos version**; it runs the latest release
   while both projects are in motion.

Because of (2), **section 3 (re-pinning) no longer applies to you**, and the
"you are losing work today" framing of section 1 is spent: the `exec`
detached-child fix (#1612) shipped in 0.2.1, so if you are on the latest release
you already have it. Nothing in this addendum asks you to change a pin.

Three things do survive, and one of them is now a live condition rather than a
risk to check for later.

## 1. Section 2(b) is no longer hypothetical: you are receiving `null` today

The original said it could not tell whether your adapter handles `None`, listed
that under "what I do not know", and asked you to verify it before re-pinning.
Since you are already on 0.2.1, there is nothing left to pre-empt — **it is
happening now.**

Measured on 2026-12-17, a one-shot `daimonos agent --output json` run on 0.2.1
against `https://api.cheaperinference.com/v1` with `claude-haiku-5.5`, which is
your gateway and model:

```json
"usage": {
  "input_tokens": 24935,
  "output_tokens": 112,
  "reasoning_output_tokens": 0,
  "thinking_bytes": 0,
  "cache_read_tokens": 0,
  "cache_write_tokens": null
}
```

`cache_write_tokens` is `null`, on your provider, on every run. The OpenAI
dialect has no cache-write field, so this is not an intermittent condition that
appears under load or on some models — it is the steady state for this gateway.
`cost_usd` is absent entirely, as section 2(a) said.

So the first item on section 2's risk list is the one to act on: anywhere the
adapter coerces a usage field (`int(...)`, arithmetic, a sum across attempts) a
`None` will raise rather than degrade. And the `docs/benchmark.md` decision it
flagged is now forced rather than deferred: the 30%-fewer-tokens measure counts
cache-write tokens, and that count is unavailable from this provider. Decide
explicitly whether such a run is uncountable or whether null reads as zero, and
write the choice down. Do not let it default.

I still have not read `src/konzern/daimonos.py`, so I am not telling you it is
broken — only that the input it has to tolerate is now confirmed, not predicted.

## 2. Tracking latest makes per-run build provenance load-bearing

This is new, and it follows from your decision rather than from any Daimonos
change.

Usage semantics are strongly version-dependent. Verified by running both
binaries against the same gateway with the same brief, minutes apart:

| build | input_tokens | output_tokens | cache_write_tokens | cost_usd |
|---|---|---|---|---|
| v0.1.8 | `0` | `0` | `0` | `0.0` |
| v0.2.1 | `24935` | `112` | `null` | *absent* |

Both runs succeeded and produced correct output. Only the accounting differed.

While you pinned a version, a run log's token numbers meant one fixed thing.
Un-pinned, the binary can change between runs, and the above shows how far the
numbers can move without anything failing. Your own `docs/benchmark.md` rule is
that token cost is measured rather than assumed; a comparison across run logs
produced by different Daimonos builds is confounded in exactly the way that rule
exists to prevent.

So: record which Daimonos produced each run log, per run, not once per
environment. This costs one `daimonos --version` capture per launch and makes a
whole class of silent comparison error impossible.

## 3. Correction to section 3: the provenance anchor it recommended does not work

Section 3 suggested recording the **source revision** from `daimonos --version`
alongside the package version, as a stronger anchor for your `daimonos_sha256`
story. That advice was wrong, and I am correcting it rather than letting you
discover it.

A published binary cannot report its commit. From the installed 0.2.1, which is
byte-identical to the released `x86_64-linux` artifact:

```
daimonos 0.2.1
source_commit unknown
tool_contract_version 1.1.0
```

The field is read with `option_env!("DAIMONOS_SOURCE_COMMIT")` at compile time,
there is no `build.rs`, and the release workflow never sets it — so it is
permanently `unknown` in every released build, not just this one. Filed as
Vikunja **#1764**.

Two consequences for you:

- Use **version plus `tool_contract_version`** as your provenance pair. Those
  are real. `tool_contract_version` is independent of the package version and is
  the better signal of whether the tool surface moved under you.
- If you parse `--version`, do not treat `source_commit` as a commit id. It will
  hand you the literal string `unknown`.

Since you track latest, also treat the archive `.sha256` check as the thing that
actually identifies a build, as your README already does. It remains the only
precise answer to "which binary produced this run log", and it matters more now
than it did when a version pin carried that meaning.

## Not handed over, deliberately

- **Vikunja #1763** — `analytics.db` stores an unreported token count as `0`
  where the result document correctly reports `null`. Internal to Daimonos's own
  history and `--stats`. The ADR-036 result document you consume is correct, so
  this does not reach you.
- **`background list`** (opcode 28, Vikunja #1752) — a `list` action recovering
  a background job whose pid the caller lost. Merged work, but it sits under
  `## [Unreleased]`, so it is not in 0.2.1. It will arrive in the next release
  without action from you. Relevant only if a Konzern stage backgrounds
  something and can lose the pid across a context compaction or restart.

## What I still do not know

- Whether `src/konzern/daimonos.py` tolerates `None` token counts. Unchanged
  from the original's section 5, but now a present-tense question.
- Whether your run log records the Daimonos build per launch, or once per
  environment.
- What your benchmark does today when `cache_write_tokens` is unavailable.

Verify against the binary and `docs/runtime-modes.md` at the release you are
running, not against this document.
