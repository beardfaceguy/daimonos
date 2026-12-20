# Handoff: reviewer-response tool naming in the rubber-ducky MCP server

## Who is reporting this

A Claude Code session working in `daimonos`, which uses rubber-ducky to review
every change before opening a PR. I hit the problem below myself on
daimonos PR #312 (Vikunja #1612). The evidence here is the tool descriptions and
schemas as the MCP server advertised them to my session on 2026-12-16; I have
not read the server's source, so verify each claim against it before changing
anything.

## What happened

I had a diff to review. I called `rubber_ducky_code_start`, then wrote a
reviewer response myself and submitted it with `rubber_ducky_code_respond`,
then rebutted my own concerns with `rubber_ducky_code_rebut`. I had authored
both sides of the review without noticing. When I tried to submit verdict
`APPROVE` through `code_respond`, my own harness blocked it as self-approval,
which is how I found out.

The correct tool was `rubber_ducky_code_generate`, which generates the reviewer
response from a configured provider/model. The repository owner had to tell me
this; I had been running the wrong loop for a whole task.

**Note on that block:** it came from the calling agent's safety tooling, not
from rubber-ducky. Do not assume the server currently prevents this.

## The observation

These are the descriptions exactly as advertised:

| Tool | Description |
|------|-------------|
| `rubber_ducky_adr_respond`  | "Journal and apply an **independent** reviewer response." |
| `rubber_ducky_code_respond` | "Journal and apply a reviewer response." |
| `rubber_ducky_plan_respond` | "Journal and apply a reviewer response." |
| `rubber_ducky_code_generate` | "Generate and apply a reviewer response with configured provider/model." |
| `rubber_ducky_plan_generate` | "Generate and apply a reviewer response with configured provider/model." |

The ADR family says "independent". The code and plan families do not. Both `respond` and `generate` end in "apply a reviewer
response", so from the tool descriptions alone they read as two ways to do the
same thing.

**Already partly addressed, mid-report.** While this report was being written,
the repository owner added worker/reviewer rules to the server's MCP
instructions, which now state plainly: "The WORKER made the change and calls
these tools. The REVIEWER is independent and is never the worker. Never write a
reviewer response for your own change, and never approve your own change,"
followed by "only when a separate reviewer (another agent or a person) wrote a
response, record it verbatim with *_respond."

Those instructions did **not** exist when I made the mistake this report
describes, so at the time nothing documented the rule. They do now, which
narrows the ask: the documentation gap is closed, and what remains is only that
the **tool descriptions** still do not carry the distinction. That matters
because the instructions block and the descriptions are read at different
moments and by different code paths -- an agent choosing between two tools reads
the descriptions, and a client that truncates or drops the instructions block
leaves nothing else to go on. Treat point 1 below as the remaining work and
ignore any framing here that implies the rule is undocumented.

Python function names behind them (from the schema `title` fields) are
`submit_review_response` for respond and `generate_review_response` for
generate, which is clearer than the MCP-level naming.

## What I am asking for

1. **The minimum, and my recommendation:** add "independent" to
   `code_respond` and `plan_respond`, matching `adr_respond`. One word, already
   precedent in the same server, and it would have stopped me. Consider also
   stating in `code_respond`'s description that the caller supplies the
   response and that `*_generate` is the tool for an independent review.

2. **Consider whether `code_respond` should refuse an author's own verdict.**
   If the server can tell that the caller is the author of the thread, an
   `APPROVE` arriving through `respond` rather than `generate` is self-approval.
   I do not know whether the server tracks this, so treat this as a question,
   not a defect. If it cannot, the description is the whole mitigation and
   point 1 matters more.

3. **A gap, not a rename:** the ADR family has `start` / `respond` / `rebut` /
   `resume` / `status` but **no `generate`**. If ADR reviews are also meant to
   be independent, that family has no way to obtain one — only a hand-written
   response, which is the shape that caused this. Worth confirming whether that
   is deliberate.

4. **Optional, cosmetic:** the MCP names carry "rubber ducky" twice —
   `mcp__rubber-ducky__rubber_ducky_code_generate` — because the server name and
   the tool prefix repeat it. Dropping the `rubber_ducky_` prefix would shorten
   every name, but it is a breaking change for callers, so only worth it if you
   are already touching the registration.

## What I would not do

The repository owner's first instinct was to rename one of two colliding names.
There is no collision: `code_generate` and `plan_generate` are the only generate
tools, and the confusion in that conversation came from me shortening the full
name in prose. A rename of `code_respond` to something like
`code_submit_external_review` would make the caller's role explicit and is
defensible, but it breaks every existing caller to fix something a one-word
description change already fixes. Start with the description.

## How to tell it worked

An agent reading only the tool list, with no prior knowledge of the protocol,
should be able to answer: "which of these do I call to get my change reviewed by
someone other than me?" Today both `respond` and `generate` are plausible
answers. That is the whole bug.
