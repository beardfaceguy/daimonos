# Agent Review Log
**Protocol:** review-protocol.md v1.3
<!-- review thread_id="release-0-2-1-bump" -->

<!-- event id="request" artifact path="release-0.2.1-release-0-2-1-bump/artifacts/round-1-review-request.diff" sha256="b6069eb79c41225144dfa50c4d5ef35d3f4d753cc5f8eceabcadb4fbf632ab4b" -->
## Review Request — Round 1
**Task:** release-0.2.1 — Release 0.2.1: version bump across the four files CI checks
**Protocol:** review-protocol.md v1.3 — respond using the Review Response format.

### Proposed Solution
Version-metadata only, no code. CI releases on a merge to master that changes the version in Cargo.toml: the `Release on merge` job tags v<version> and dispatches release.yml, which builds five targets, cuts the GitHub Release, and publishes to the MCP Registry. `.github/scripts/release-version.sh` requires four files to agree, and tests/test_release_version.py runs that check on each PR.

So this commit does exactly four things:

1. Cargo.toml: version 0.2.0 -> 0.2.1
2. Cargo.lock: the `daimonos` package entry, 0.2.0 -> 0.2.1. Anchored on the name+version pair with an assert of exactly one match, because other crates in the lock share the string `version = "0.2.0"`.
3. server.json: 0.2.0 -> 0.2.1
4. CHANGELOG.md: the accumulated `[Unreleased]` content becomes `## [0.2.1] - 2026-12-16`, with a fresh empty `[Unreleased]` left above it.

The only non-mechanical edit is in the CHANGELOG: the try_tool entry was filed under `### Fixed` when #1751 landed, but it adds a new Starlark builtin rather than fixing a defect, so it is moved into a new `### Added` subsection within the 0.2.1 section. No wording changed; the paragraph is identical, only relocated.

The release ships the #1734/#1742/#1746/#1747/#1749/#1750/#1751 fixes already on master. No source file is touched.

### Relevant Code / Diff
diff --git a/CHANGELOG.md b/CHANGELOG.md
@@ -7,6 +7,18 @@
 
 ## [Unreleased]
 
+## [0.2.1] - 2026-12-16
+
+### Added
+
+- `execute_script` gains `try_tool(name, ...)`, which reports a failed call as
+  `{ok: False, error: ...}` instead of ending the script. Starlark has no
+  `try`/`except` and every failure inside `tool()` is fatal, so a script that
+  probes anything it is not already sure of could not be written at all. It
+  dispatches through the same policy gate as `tool()`, so it cannot reach a tool
+  the run's allowlist refuses. `tool()` is unchanged and still fail-fast
+  (vikunja #1751).
+
 ### Fixed
 
 - A script whose inner tool call fails no longer discards the work it did first.
@@ -19,14 +31,6 @@
   caller that did not know about the new field would read a failed script as a
   clean one.
 
-- `execute_script` gains `try_tool(name, ...)`, which reports a failed call as
-  `{ok: False, error: ...}` instead of ending the script. Starlark has no
-  `try`/`except` and every failure inside `tool()` is fatal, so a script that
-  probes anything it is not already sure of could not be written at all. It
-  dispatches through the same policy gate as `tool()`, so it cannot reach a tool
-  the run's allowlist refuses. `tool()` is unchanged and still fail-fast
-  (vikunja #1751).
-
 - A tool call that carries no tool name is answered as the malformed call it is,
   instead of being dispatched as a tool lookup. An empty `function.name` reached
   the availability check and came back as `tool '' not available in agent mode`,

diff --git a/Cargo.lock b/Cargo.lock
@@ -950,7 +950,7 @@
 [[package]]
 name = "daimonos"
-version = "0.2.0"
+version = "0.2.1"
 dependencies = [

diff --git a/Cargo.toml b/Cargo.toml
@@ -1,6 +1,6 @@
 [package]
 name = "daimonos"
-version = "0.2.0"
+version = "0.2.1"

diff --git a/server.json b/server.json
@@ -1,5 +1,5 @@
-  "version": "0.2.0",
+  "version": "0.2.1",


### Known Concerns
1. This PR cannot be verified the way a code change can. The release only happens on MERGE, and the one thing that could go wrong -- the four files disagreeing -- is checked by a CI job that runs on this PR. So the honest verification is 'CI passes on the PR', not anything I can assert locally. I ran release-version.sh by hand and it agreed, but that is the same check CI runs, not an independent one.
2. Master currently has the #1750/#1751 entries under `[Unreleased]`, and PR #312 (the #1612 fix) adds new entries there too. This branch moves those same entries into `[0.2.1]`. Whichever of the two merges second will hit a CHANGELOG conflict. I have flagged this to the repository owner and recommended merging the release first, but the conflict is real and unavoidable in one of the two orders.
3. A failed release.yml run leaves the tag v0.2.1 existing without a GitHub Release, and later merges to master do NOT retry, because the `Release on merge` job only acts when no tag exists. Recovery is manual: re-run the failed jobs, or `gh workflow run release.yml --ref v0.2.1 -f tag=v0.2.1`. That is pre-existing CI behaviour, not something this PR changes, but it means the merge is effectively one-shot.
4. Moving the try_tool entry from Fixed to Added is a judgement call about an entry that already shipped in a merged PR's changelog text. It is more accurate, but it does edit history that a reader of PR #311 might have seen under a different heading.
5. This release unblocks a downstream consumer (Konzern) that pins 0.1.8 by checksum, so the publish has an external effect beyond this repository. I am not changing anything about that pinning here, but the merge is not purely internal.

### Specific Questions for Reviewer
1. Is 0.2.1 the right version for this content? The release contains seven bug fixes plus one new Starlark builtin (try_tool). A new user-visible API surface arguably makes it a minor bump (0.3.0) rather than a patch, under the semver the CHANGELOG header claims to follow. I chose patch because try_tool is additive and the repository is pre-1.0, but I would rather be told I am wrong before a tag exists than after.
2. Should the CHANGELOG's `### Added` subsection precede `### Fixed` within the 0.2.1 section, as I have it? Keep a Changelog's canonical order is Added/Changed/Deprecated/Removed/Fixed/Security, which this follows, but the repository's prior releases may have an established order I should match instead.
3. Is there anything beyond the four files that a release is expected to touch in this repository -- mcpb/manifest.json, glama.json, Dockerfile, or the distro build -- that release-version.sh does not check and that I have therefore missed?

<!-- event id="round1-generated-review" reviewer.model="claude-opus-4.6" reviewer.provider="anthropic" reviewer.validation_attempts="1" -->
## Review Response — Round 1
**Position:** AGREE

### Blocking Concerns
None.

### Non-Blocking Suggestions
S1. The CHANGELOG date is 2026-12-16. If the PR is not expected to merge on exactly that date, consider updating it to the actual merge date right before merging (or documenting that the date is 'as-committed' and may drift). This is cosmetic but avoids a stale or future-dated release entry.
S2. Re question 1 (patch vs minor): 0.2.1 is defensible for a pre-1.0 project where try_tool is additive, but you may want to add a one-line note in the PR description acknowledging that try_tool is new API surface and explaining the patch-level choice, so future maintainers can find the reasoning without re-reading this review.
S3. Re question 3 (other files): I see no evidence in the diff or description that mcpb/manifest.json, glama.json, Dockerfile, or distro-build files carry a version string. If any of them do and release-version.sh does not check them, that is a latent gap in CI — worth a follow-up issue even if it is out of scope for this PR.

**Verdict:** APPROVE
