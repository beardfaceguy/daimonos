# Agent Review Log
**Protocol:** review-protocol.md v1.3
<!-- review thread_id="vikunja-1752-background-list" -->

<!-- event id="request" artifact path="1752-1752-background-list/artifacts/round-1-review-request.diff" sha256="685ffb8a6c50a3c9391fa9b60e4e3e589d58e318618ab6baf43a08894cc0c412" -->
## Review Request — Round 1
**Task:** 1752 — background gains a list action, so a lost pid no longer strands a running job
**Protocol:** review-protocol.md v1.3 — respond using the Review Response format.

### Proposed Solution
#1612 exported the background job lifecycle as `background` with start/poll/kill. Both poll and kill require the pid start returned, so an agent that loses it -- compacted context, a new session on the same workspace, a crash between turns -- had no way back to a running job. `Session::bg_processes` held every live job all along; it was simply unreachable. Same shape as #1612 itself: state the runtime has that the agent cannot see.

**The opcode.** New `BG_LIST = 28`, registered in all three places AGENTS.md requires: `protocol::op`, the `ops/mod.rs` dispatcher, and `ops/schema.rs`. Not 27: `APPEND` holds that. My first attempt shipped 27 and was caught only because two arms of one `match` made it an unreachable pattern -- a number I had 'verified' free by misreading `grep -c` returning 1 as 'no match'. Hence a test asserting BG_LIST differs from the neighbours it could plausibly collide with.

**The listing is observation-only, and that is the whole design.** `ManagedChild::try_wait` calls `settle_group()` on a finished child, and settling SIGKILLs the process group (#1612, which I wrote). So a `list` built on `try_wait` would destroy the surviving descendants of any job whose leader had already exited -- a read turning destructive, on the exact state the caller is trying to recover. There was no non-settling status check, so I added `ManagedChild::peek_status` (and a delegating `ManagedBackground::peek_status`): it reaps the child and stops there. Tokio caches the status, so the group is still retired by whichever call concludes the job -- `try_wait`, `terminate`, or `Drop`. Removal stays with `poll`, which is where a caller asks for a result.

**The command had to be stored.** Nothing recorded it: `ManagedBackground` held only the child, the artifact path and the drain handles, and the spawn `label` is just `bg-<pid>`. A listing of bare numbers does not let an agent decide which job to keep, so `ManagedBackground` gained a `command` field, set from a new `command_line` parameter on `spawn` (one caller, so the signature change is contained).

**Shape.** `{"jobs": [{"pid", "command", "running", "exit"?, "log"?}]}`, sorted by pid for determinism, no redundant `count`. `log` is advertised only when an artifact was written, matching `start` under no-spill (ADR-021/FR-11). A status read that errors sets `running` to JSON null plus an `error`, rather than guessing: `true` would strand a finished job in the caller's model and `false` would invite abandoning a live one, which is the failure `.cursor/rules/fail-closed-fallbacks.mdc` forbids.

**No parameter was added** -- `action` gained an enum value -- so `DEFAULT_PARAMETER_DESCRIPTION_COUNT` stays 162.

Verification: cargo test 2397 passed / 0 failed (2393 baseline plus 4 new), clippy -D warnings and fmt clean, the three new pytest cases pass; the full pytest suite is running.

### Relevant Code / Diff
diff --git a/src/managed_process.rs b/src/managed_process.rs
@@ impl ManagedChild
     pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
         let status = self.child.try_wait()?;
         if status.is_some() {
             self.settle_group();
         }
         Ok(status)
     }
+
+    /// Read the exit status without retiring the process group (#1752).
+    ///
+    /// [`Self::try_wait`] settles on a finished child, and settling SIGKILLs the
+    /// group -- so using it to *observe* a job would destroy the surviving
+    /// descendants of one that had already exited. An enumeration must not
+    /// change what it enumerates, so this reaps the child and stops there; the
+    /// group is still retired by whichever call concludes the job (`try_wait`,
+    /// `terminate`, or `Drop`). Tokio caches the status, so a later `try_wait`
+    /// returns the same value and settles then.
+    pub fn peek_status(&mut self) -> io::Result<Option<ExitStatus>> {
+        self.child.try_wait()
+    }

@@ struct ManagedBackground
 pub struct ManagedBackground {
     pub child: ManagedChild,
+    /// The command line this job was started with, kept so `background list`
+    /// can name a job whose pid the caller no longer has (#1752). Nothing else
+    /// records it: the spawn `label` is only `bg-<pid>`, for the artifact file.
+    pub command: String,
     pub output_path: Option<PathBuf>,

@@ ManagedBackground::spawn signature and construction
         cfg: &ProcessConfig,
         label: &str,
         save_full_output: bool,
+        command_line: String,
     ) -> io::Result<Self> {
@@
         Ok(Self {
             child,
+            command: command_line,
             output_path,

@@ impl ManagedBackground
     pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
         self.child.try_wait()
     }
+
+    /// Observation-only status, for `background list` (#1752). See
+    /// [`ManagedChild::peek_status`] for why a listing must not use `try_wait`.
+    pub fn peek_status(&mut self) -> io::Result<Option<ExitStatus>> {
+        self.child.peek_status()
+    }

diff --git a/src/protocol.rs b/src/protocol.rs
     pub const KILL: u8 = 11;
+    /// Enumerate this session's background jobs (#1752). Appended at the next
+    /// free number rather than beside BG/POLL/KILL, which 9-11 fill. 0-27 are
+    /// taken -- including `APPEND` at 27 and the reserved, undispatched `GIT`
+    /// at 15, which must not be built on -- so this is 28.
+    pub const BG_LIST: u8 = 28;

diff --git a/src/ops/mod.rs b/src/ops/mod.rs
         protocol::op::KILL => exec_ops::kill(session, &op).await,
+        protocol::op::BG_LIST => exec_ops::bg_list(session).await,

diff --git a/src/ops/schema.rs b/src/ops/schema.rs
         op_schema(11, "kill", "Kill background process", &[("n", "pid", true)]),
+        op_schema(28, "bg_list", "List background jobs", &[]),

diff --git a/src/ops/exec_ops.rs b/src/ops/exec_ops.rs
+/// Render a command and its arguments for identification in a listing (#1752).
+///
+/// For naming a job, not for re-execution: an argument containing spaces is not
+/// quoted, so the rendering is not round-trippable back into argv.
+fn display_command(command: &str, args: &[String]) -> String {
+    if args.is_empty() {
+        return command.to_string();
+    }
+    format!("{command} {}", args.join(" "))
+}
+
+/// Enumerate this session's background jobs (#1752).
+///
+/// Observation only. It reports a finished job rather than reaping it, and uses
+/// `peek_status` instead of `try_wait` precisely because settling SIGKILLs the
+/// process group: listing a job whose leader had exited would otherwise destroy
+/// descendants that were still running (#1612). Removal stays with `poll`.
+pub async fn bg_list(session: &mut Session) -> Response {
+    let mut pids: Vec<u32> = session.bg_processes.keys().copied().collect();
+    pids.sort_unstable();
+
+    let mut jobs = Vec::with_capacity(pids.len());
+    for pid in pids {
+        let Some(process) = session.bg_processes.get_mut(&pid) else {
+            continue;
+        };
+        let mut entry = json!({ "pid": pid, "command": process.command });
+        match process.peek_status() {
+            Ok(Some(exit)) => {
+                entry["running"] = json!(false);
+                entry["exit"] = json!(exit.code().unwrap_or(-1));
+            }
+            Ok(None) => {
+                entry["running"] = json!(true);
+            }
+            // Say the state is unknown rather than picking one.
+            Err(e) => {
+                entry["running"] = serde_json::Value::Null;
+                entry["error"] = json!(format!("status unavailable: {e}"));
+            }
+        }
+        if let Some(path) = &process.output_path {
+            entry["log"] = json!(path.to_string_lossy());
+        }
+        jobs.push(entry);
+    }
+
+    Response::ok(json!({ "jobs": jobs }))
+}
+
@@ bg(): pass the command line through
         &format!("bg-{pid}"),
         session.cfg.tool_output.save_full_output,
+        display_command(&cmd, &args),
     ) {

diff --git a/src/tools.rs b/src/tools.rs
-                    "action": {"type": "string", "enum": ["start", "poll", "kill"]},
+                    "action": {"type": "string", "enum": ["start", "poll", "kill", "list"]},
@@
+                    // No pid: the listing is how a caller without one recovers it
+                    // (#1752).
+                    "list" => Ok(Request::Single(Op {
+                        c: protocol::op::BG_LIST,
+                        ..Default::default()
+                    })),
                     "poll" | "kill" => {

diff --git a/prompts/tool_descriptions.toml b/prompts/tool_descriptions.toml
-action = "start, poll or kill"
+action = "start, poll, kill or list"
 (full/terse descriptions gain `list`)

diff --git a/src/ops/exec_ops.rs tests, src/tools.rs tests
+ bg_list_names_a_job_whose_pid_the_caller_lost
+ listing_a_finished_job_does_not_kill_its_descendants  (cfg(unix); proves liveness
+   positively, because a zombie answers kill(pid, 0))
+ background_list_needs_no_pid
+ background_list_opcode_is_its_own

diff --git a/tests/test_exec.py b/tests/test_exec.py
+ test_background_list_recovers_a_pid_the_caller_lost  (uses only the listing's pid
+   to kill, then asserts the listing empties)
+ test_background_list_is_empty_with_no_jobs
+ test_background_list_takes_no_pid


### Known Concerns
1. My first version of the descendant-safety test passed under mutation, twice, for two different reasons. First the leader had not reliably exited, so `try_wait` returned None and never settled; I added an assertion that the listing reports `running: false` to pin that down. It still passed, because I was proving liveness with `kill(pid, 0)` -- and a SIGKILLed process is a zombie until init reaps it, and a zombie answers that probe. The same zombie subtlety as #1612, hit from the opposite side. The test now proves liveness positively (the descendant writes a file a second after the listing) and does fail under mutation. But I asserted coverage I did not have twice in one change.
2. `background list` is refused outright under `--read-only`, because run_policy classifies per tool and `background` is OpaqueEffect for its start action. Listing is a pure read, so a read-only session cannot see its own jobs. Defensible as fail-closed and unchanged from #1612, but it is a real gap and arguably the action enum has outgrown a per-tool classification.
3. `peek_status` reaps the child without retiring the group, so for a finished job the group kill is deferred until poll, kill or Drop. That is strictly less destructive than before and matches what already happens when a job is never polled, but it does mean a listing can leave a reaped leader whose descendants run on with no owner until the session ends.
4. `display_command` joins argv with spaces and does not quote, so a job started with an argument containing spaces renders ambiguously. It is for naming a job, not for re-execution, and the doc comment says so -- but an agent could reasonably try to reconstruct a command from it.
5. The listing reports jobs that have finished but were never polled, which I consider a feature (it is how you discover completion without guessing a pid). It does mean `jobs` is not strictly 'running jobs', and the field name `running` carries that distinction rather than the collection name.
6. I did not add a pytest case for the finished-but-unpolled listing, only Rust coverage. The end-to-end path for that state is therefore argued from the unit level.

### Specific Questions for Reviewer
1. Should `background list` be permitted under `--read-only`? It is a pure read of session state, but run_policy classifies whole tools, so permitting it means either splitting the classification per action or carving out an exception. I left it refused and did not change the policy, since widening a read-only session's surface is not something a follow-up bug fix should do unasked.
2. Is `BG_LIST = 28` right, or should the background opcodes have been renumbered contiguously? 9/10/11 are start/poll/kill and 28 is far away, which is ugly, but renumbering a published protocol to be tidy seemed clearly wrong. SNAP_LIST/SNAP_DELETE at 25/26 set the precedent of appending rather than regrouping.
3. Should `poll` stop removing a finished job now that `list` exists? Today the poll that observes an exit removes the entry, so a job can be listed, then polled, and then vanish from subsequent listings. That is coherent (poll is the 'collect the result' call) but it means two readers of the same session race for a result. I did not change it.
4. Is deferring the group retirement for a listed-but-unpolled finished job acceptable, or should `list` adopt the job for cleanup somehow? I judged that a read must not clean up, but it does leave ownerless descendants for longer than before.

<!-- event id="1752-review-round-1" reviewer.model="claude-opus-4.6" reviewer.provider="anthropic" reviewer.validation_attempts="1" -->
## Review Response — Round 1
**Position:** AGREE

### Blocking Concerns
None.

### Non-Blocking Suggestions
S1. The `exit.code().unwrap_or(-1)` path in `bg_list` silently maps signal-killed processes (which have no code on Unix) to `-1`. Consider using `exit.code().map(json!).unwrap_or_else(|| json!({ "signal": exit.signal().unwrap_or(-1) }))` or at minimum documenting that `-1` means 'terminated by signal, code unavailable'. An agent that sees `exit: -1` has no way to distinguish 'killed by SIGKILL' from 'killed by SIGTERM' from 'platform quirk'.
S2. Known concern 4 (unquoted `display_command`) could be cheaply mitigated by shell-quoting arguments that contain whitespace or special characters (e.g. wrapping each arg in single quotes with internal single-quote escaping). Even if the field is documented as not round-trippable, agents will try to parse it, and ambiguous rendering is a predictable source of confusion. Low effort, high signal improvement.
S3. Consider adding the missing pytest case for the finished-but-unpolled listing path (known concern 6). The Rust unit coverage is good, but an end-to-end test for this state would close the gap the author already identified and prevent regressions in the JSON shape for that case.
S4. The doc comment on `peek_status` says 'Tokio caches the status, so a later `try_wait` returns the same value and settles then.' This is a critical correctness assumption — if Tokio ever changes that caching behaviour, `peek_status` followed by `try_wait` would lose the exit status. Consider adding an assertion or test that explicitly verifies `try_wait` still returns the status after `peek_status` has observed it, to guard against future Tokio upgrades.
S5. Minor: the `op_schema` registration for `bg_list` uses an empty parameter slice `&[]`, which is correct, but the schema entry description 'List background jobs' could benefit from noting that listing is observation-only and does not affect job state, mirroring the care taken in the code comments. This helps tool-description consumers (agents) set expectations.

**Verdict:** APPROVE
