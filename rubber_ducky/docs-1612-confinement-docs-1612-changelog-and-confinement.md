# Agent Review Log
**Protocol:** review-protocol.md v1.3
<!-- review thread_id="docs-1612-changelog-and-confinement" -->

<!-- event id="request" artifact path="docs-1612-confinement-docs-1612-changelog-and-confinement/artifacts/round-1-review-request.diff" sha256="f2797833563ec475ee44553d4a7309296c5407328af8148c24e46c4df8a27556" -->
## Review Request — Round 1
**Task:** docs-1612-confinement — Correct the 0.2.1 changelog record and the stale confinement claim in AGENTS.md
**Protocol:** review-protocol.md v1.3 — respond using the Review Response format.

### Proposed Solution
Documentation only. No source file, no version file, no test.

**1. CHANGELOG: the #1612 entries are filed as unreleased but shipped in 0.2.1.**

This is my own error, made while resolving a merge conflict on the release PR. PR #312 (#1612) merged to master AFTER the 0.2.1 release branch was cut, which is what I reasoned from. But resolving the CHANGELOG conflict meant merging master INTO the release branch, which pulled #1612's code into the release -- a merge I had performed myself an hour earlier. I filed the entries under `[Unreleased]` anyway, and justified it in the merge commit message as avoiding a false claim, when the true claim was the opposite.

Verified: `v0.2.1` and `origin/master` are the same commit, `b83d3b9`. At that tag, `src/tools.rs` contains `name: "background"`, `src/ops/exec_ops.rs` contains `retired_descendants`, and `src/managed_process.rs` contains `fn settle_group`. The published binaries have the fix. So the shipped CHANGELOG contradicts its own tag.

Fix: move the `background` entry into `[0.2.1]`'s `### Added` (after try_tool) and the `exec` entry into its `### Fixed` (first, matching its merge order), leaving `[Unreleased]` empty.

**2. AGENTS.md states absolutely that there is no confinement.**

The note read: "It is **not** a filesystem boundary -- daimonos can read, write, and exec any path on the system. There is no confinement." The last sentence is false. `--confine-paths` restricts local filesystem access to a fixed root and `--confine-root <PATH>` sets it (an explicit root also enables confinement); both are global, default off, ADR-022, enforced through `src/path_policy.rs`. `--read-only` separately prohibits every workspace mutation. The modules `path_policy.rs`, `confined_ignore.rs` and `offline_tools.rs` are all in tree, and `[reviewer.tool_limits]` in `daimonos.default.toml` configures confined path resolution.

The default behaviour the note describes is correct, so the fix scopes the claim to the default and names the opt-in rather than deleting the warning: an agent reading this file must still not assume a boundary is in effect.

Verification: only AGENTS.md and CHANGELOG.md change. `release-version.sh` still reports 0.2.1 and exits 0; `tests/test_release_version.py` passes 12/12. No version file is touched, so no release is triggered -- and `v0.2.1` already exists, which independently prevents one.

### Relevant Code / Diff
diff --git a/AGENTS.md b/AGENTS.md
@@ -36,3 +36,11 @@
-> **Note:** The workspace is the default base for relative paths and the
-> trigram search index. It is **not** a filesystem boundary -- daimonos can
-> read, write, and exec any path on the system. There is no confinement.
+> **Note:** By default the workspace is the base for relative paths and the
+> trigram search index, **not** a filesystem boundary -- daimonos can read,
+> write, and exec any path on the system.
+>
+> Confinement exists, but is opt-in. `--confine-paths` restricts local
+> filesystem access to a fixed root, and `--confine-root <PATH>` sets that root
+> (defaulting to the workspace; passing it explicitly also enables
+> confinement). Both are global flags, default off, and are enforced through
+> `src/path_policy.rs` -- see ADR-022. `--read-only` separately prohibits every
+> workspace mutation. Do not assume either is in effect: unless a run sets
+> them, there is no boundary.

diff --git a/CHANGELOG.md b/CHANGELOG.md
@@ -8,24 +8,22 @@
 ## [Unreleased]
 
-### Added
-
-- `background`, a tool for a command that must outlive the call: actions
-  `start`, `poll` and `kill`. [...]
-
-### Fixed
-
-- `exec` no longer reports plain success for a background process it destroyed.
-  [...]
-
 ## [0.2.1] - 2026-12-15
 
 ### Added
 
 - `execute_script` gains `try_tool(name, ...)` [...]
 
+- `background`, a tool for a command that must outlive the call: actions
+  `start`, `poll` and `kill`. The opcodes behind it (9, 10, 11) have always
+  implemented background jobs, but were never exported [...] (vikunja #1612).
+
 ### Fixed
 
+- `exec` no longer reports plain success for a background process it destroyed.
+  It owns its child's Unix process group and SIGKILLs the group once the call
+  settles, which is deliberate and unchanged [...] (vikunja #1612).
+
 - A script whose inner tool call fails no longer discards the work it did first.
   [...]
 
 - A tool call that carries no tool name is answered as the malformed call it is,
   [...]


### Known Concerns
1. Editing the changelog of an already-published release is editing history. The 0.2.1 tarballs and the MCP Registry entry carry the wrong text permanently; only the repository is corrected. An alternative is to leave 0.2.1 as shipped and note the error under [Unreleased] instead. I chose to correct it because the file's purpose is to tell a reader what a version contains, and leaving a known-false statement in place to preserve a published artifact's text serves nobody -- but it is a defensible disagreement.
2. I am the author of the mistake being fixed here, which makes me a poor judge of whether the fix is proportionate or whether I am tidying away an embarrassment. The Vikunja task and the downstream Konzern handoff already carry explicit corrections, so the record of the error is preserved outside this diff.
3. The AGENTS.md rewrite names flags and a module path. Those become stale the moment the flags are renamed, which is the same failure mode as the claim being fixed. A less specific wording would age better but would be less useful to an agent deciding whether a boundary is in effect.
4. I have not verified that `--confine-paths` actually works, only that it is declared, documented against ADR-022, and backed by modules in tree. The note now tells readers confinement exists; if the flag were a stub, that would be a new wrong claim. Reading cli.rs and path_policy.rs is weaker evidence than exercising it.
5. I did not check whether other docs (README.md, docs/install.md, docs/runtime-modes.md) repeat the same absolute 'no confinement' claim. If they do, this fixes one copy of a duplicated error.

### Specific Questions for Reviewer
1. Is correcting a published release's changelog section the right call, or should a shipped section be immutable with corrections appended under [Unreleased]? The repository's release process does not say.
2. The `exec` entry is placed first in [0.2.1]'s `### Fixed`, and `background` second in `### Added` after try_tool. Is there a convention in this repository for ordering entries within a section -- merge order, severity, or alphabetical? I used merge order.
3. Should the AGENTS.md note cross-reference docs/runtime-modes.md or ADR-022 by link rather than naming src/path_policy.rs, given that a source path in a guidance file is the most fragile thing in this diff?

<!-- event id="round1-generated-review" reviewer.model="claude-opus-4.6" reviewer.provider="anthropic" reviewer.validation_attempts="1" -->
## Review Response — Round 1
**Position:** PARTIAL

### Blocking Concerns
B1. The AGENTS.md rewrite references `src/path_policy.rs` — a source-code path inside a guidance file aimed at agents. Known concern #3 and question #3 both flag this as the most fragile element of the diff, and I agree it is a problem worth blocking on. If that module is ever renamed, moved, or split, the note silently becomes misleading in a way that is structurally identical to the bug being fixed. Replace the source path with a stable cross-reference (e.g., `docs/runtime-modes.md` or `ADR-022`) or, at minimum, with a documentation path that is maintained as part of the release process. The ADR number is already mentioned in the same sentence, so dropping the source path and linking ADR-022 instead costs nothing and is strictly more durable.
B2. Known concern #5 notes that other docs (README.md, docs/install.md, docs/runtime-modes.md) may repeat the absolute 'no confinement' claim. The proposed solution acknowledges this was not checked. Before merging, please grep for variants of 'no confinement' / 'there is no.*boundary' across the repository and either (a) confirm no other occurrence exists, or (b) include fixes for any duplicates in this same PR. Shipping a correction in one file while leaving the identical false statement elsewhere actively harms trust in the docs.

### Non-Blocking Suggestions
S1. The new AGENTS.md paragraph is noticeably longer and more technical than the note it replaces. Consider tightening it to two sentences: one stating default behaviour (no boundary) and one naming the opt-in flags, deferring details to ADR-022. Agents scanning this file benefit from brevity; the current eight-line block risks being skimmed past.
S2. On question #1 (correcting a published changelog section vs. appending under [Unreleased]): I lean toward correcting in place as proposed, since CHANGELOG.md's purpose is telling readers what a tagged version contains. However, adding a one-line editor's note such as '<!-- Corrected 2026-12-XX: entries originally filed under [Unreleased] -->' at the top of the [0.2.1] section would preserve the audit trail inside the file itself, complementing the external records in Vikunja and the merge history.
S3. On question #2 (entry ordering): merge order is a fine default; just confirm it matches the existing convention in [0.2.1]'s other entries. The two existing Fixed entries appear in merge order already, so consistency is preserved — but a one-line comment in the commit message noting 'entries ordered by merge date' would help future contributors.

**Verdict:** REVISE

<!-- event id="round1-rebuttal" artifact path="docs-1612-confinement-docs-1612-changelog-and-confinement/artifacts/round-1-rebuttal.diff" sha256="5f6dd03de334d7e9ebb49edddf396c28d936506ccdb7432b9ad9307e1d94cc0c" -->
## Rebuttal — Round 1
**Position:** AGREE

### Responses to Blocking Concerns
Re B1: ACCEPT — Accepted and applied. `src/path_policy.rs` is gone from the note, replaced by a link to `docs/adr/022-shared-filesystem-authority.md`. The reasoning is right and worth stating plainly: a stale source path inside a normative claim fails exactly the way the claim being fixed failed -- silently, while still reading as authoritative.

One qualification, offered as context rather than a defence: AGENTS.md already cites `src/` paths seven times elsewhere, so a source path in that file is not itself off-convention. The distinction that makes you right is that those other citations are a repo map -- a reader who finds a moved file notices immediately -- whereas this one underwrites a claim an agent acts on without checking. The ADR link is also better on its own merits: it reaches the reasoning, not just the enforcement point.
Re B2: ACCEPT — Accepted, and checked rather than assumed. Grepped the repository's markdown for `no confinement`, `not a filesystem boundary` and `there is no.{0,15}boundary`, excluding the review logs and handoff drafts. **Zero occurrences outside AGENTS.md** -- the only hit is the new line I had just written. The claim had a single copy, so option (a) holds and nothing else needs fixing in this PR.

Worth recording that this was a real gap in my verification, not merely a theoretical one: I had listed it as a known concern and shipped the diff to review without resolving it. The grep took one command.

### Revised Code / Diff
diff --git a/AGENTS.md b/AGENTS.md
@@ B1: source path replaced with the ADR; S1: tightened to two paragraphs
-> **Note:** The workspace is the default base for relative paths and the
-> trigram search index. It is **not** a filesystem boundary -- daimonos can
-> read, write, and exec any path on the system. There is no confinement.
+> **Note:** By default the workspace is the base for relative paths and the
+> trigram search index, **not** a filesystem boundary -- daimonos can read,
+> write, and exec any path on the system.
+>
+> Confinement is opt-in: `--confine-paths` restricts filesystem access to a
+> fixed root and `--confine-root <PATH>` sets it (passing a root also enables
+> confinement), while `--read-only` prohibits every workspace mutation. All are
+> global flags, default off -- see
+> [ADR-022](docs/adr/022-shared-filesystem-authority.md). Do not assume any of
+> them is in effect.

diff --git a/CHANGELOG.md b/CHANGELOG.md
@@ S2: editor's note recording that the distributed copy differs
 ## [0.2.1] - 2026-12-15
 
+<!-- Corrected 2026-12-16: the two vikunja #1612 entries were originally
+     filed under [Unreleased]. They shipped in 0.2.1 -- the tag and master are
+     the same commit -- so the copy distributed with the 0.2.1 artifacts
+     understates that release. Entries are ordered by merge date. -->
+
 ### Added
 
 - `execute_script` gains `try_tool(name, ...)` [...]
+
+- `background`, a tool for a command that must outlive the call [...] (vikunja #1612).
 
 ### Fixed
 
+- `exec` no longer reports plain success for a background process it destroyed.
+  [...] (vikunja #1612).
+
 - A script whose inner tool call fails no longer discards the work it did first.
 - A tool call that carries no tool name is answered as the malformed call it is,

Unchanged from round 1: the entry relocation itself, and the empty
`[Unreleased]` section left behind.

Re-verified after these edits: `grep -c path_policy AGENTS.md` is 0, only
AGENTS.md and CHANGELOG.md are modified, no version file is touched,
`release-version.sh` reports 0.2.1 and exits 0, and
`tests/test_release_version.py` passes 12/12.

### New Points
R1. On S1 (length): accepted in part. The block is now two paragraphs instead of four, and drops the enforcement-module detail along with the source path. I did not cut it to two sentences, because the operative instruction -- 'Do not assume any of them is in effect' -- is the only part that changes an agent's behaviour, and it needs the flags named to be actionable. An agent that skims a two-sentence note and assumes confinement is on is the failure this note exists to prevent.
R2. On S2 (an editor's note in the file): accepted, and it turned out to be more than an audit trail. Added as an HTML comment at the top of the `[0.2.1]` section. The point I had missed is that the CHANGELOG shipped *inside* the 0.2.1 artifacts and in the MCP Registry entry cannot be corrected -- those copies permanently understate the release. A reader comparing the repository's 0.2.1 section against the one in their downloaded tarball will find them different, and nothing would have explained why. The comment says so explicitly.
R3. On S3 (ordering): confirmed against the file rather than asserted. The two pre-existing `### Fixed` entries in `[0.2.1]` are in merge order (#1751 then #1750), and placing the `exec` entry first preserves that, since #1612 merged after both. 'Entries are ordered by merge date' is now stated in the CHANGELOG comment itself as well as the commit message, so it is discoverable from the file rather than only from history.

**Requesting:** RE-REVIEW

<!-- event id="round2-generated-review" reviewer.model="claude-opus-4.6" reviewer.provider="anthropic" reviewer.validation_attempts="1" -->
## Review Response — Round 2
**Position:** AGREE

### Blocking Concerns
None.

### Non-Blocking Suggestions
S4. The ADR link in AGENTS.md uses a relative path (`docs/adr/022-shared-filesystem-authority.md`) without a leading `./`. This works on GitHub's renderer but may not resolve correctly in all Markdown viewers or when the file is served from a different base. Consider prefixing with `./` for explicitness, i.e. `[ADR-022](./docs/adr/022-shared-filesystem-authority.md)`. Minor and non-blocking.

### Responses to Prior Points
Re B1: The revised diff confirms `src/path_policy.rs` is removed and replaced with a relative link to `docs/adr/022-shared-filesystem-authority.md`. The qualification about other `src/` paths in AGENTS.md being a repo map rather than underwriting a normative claim is well put and matches why this particular usage was problematic. Satisfied.
Re B2: The grep results are exactly what was needed: zero occurrences outside AGENTS.md. Option (a) confirmed. I appreciate the candour that this was a real gap rather than a theoretical one — the fact that it took one command is precisely why it should have been done before the first submission, but it is done now and the concern is resolved.
Re R1: Fair reasoning. The two-paragraph version is a good compromise: shorter than the original eight-line block, but retaining the operative instruction ('Do not assume any of them is in effect') with enough context to be actionable. I'm satisfied with this landing point.
Re R2: The HTML comment is better than what I suggested. Explicitly noting that the distributed copy understates the release addresses the artifact-divergence problem I hadn't fully thought through. Including the ordering convention in the same comment is a nice touch.
Re R3: Verified claim accepted: merge-order convention confirmed against existing entries, and now documented both in the CHANGELOG comment and the commit message. Nothing further needed.
B1: resolved
B2: resolved

**Verdict:** APPROVE
