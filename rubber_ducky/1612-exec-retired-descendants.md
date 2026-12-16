# Agent Review Log
**Protocol:** review-protocol.md v1.3
<!-- review thread_id="vikunja-1612-exec-detached-child" -->

<!-- event id="request" artifact path="1612-exec-retired-descendants/artifacts/round-1-review-request.diff" sha256="6a09679aa86fc8f4deebebdc6d9753cf674c09f0a67157d1981012deba7d3552" -->
## Review Request — Round 1
**Task:** 1612 — exec silently kills detached background children; expose the background job lifecycle
**Protocol:** review-protocol.md v1.3 — respond using the Review Response format.

### Proposed Solution
Two parts.

(a) HONEST SIGNAL. `ManagedChild::spawn` puts every child in a fresh process group (`process_group(0)`), and `finish_group()` does `kill(-group, SIGKILL)`. That is reached from `wait()`, `try_wait()` AND `Drop`, so it fires on the NORMAL SUCCESS path, not only on cancellation. A `nohup ... &` descendant therefore dies microseconds after exec returns `exit 0` plus a live-looking pid. Reproduced: pid dead 2s later. The kill predates #1544 (it came from #1317's 'process group remains owned until settlement'), so the POLICY is intended and I did not change it. The defect is that it is silent. Fix: in `finish_group()`, before the SIGKILL, probe whether the group still holds a RUNNING member; record it on `ManagedChild`; carry it on `ManagedOutput`; add `retired_descendants: true` plus an actionable `warn` to exec's success response, via one helper called from both success returns.

The probe is two-step on purpose. `kill(-group, 0)` is one cheap syscall and answers 'empty' for the overwhelming majority of calls. But a ZOMBIE still answers it while executing no code, so a bare signal probe would report a background job that COMPLETED as one this call destroyed -- the same false confidence the bug is about. Only when something answers do we pay for a /proc scan that excludes state 'Z'. The `/proc/<pid>/stat` parse splits on the LAST `') '` because the executable name is parenthesised and may itself contain spaces and parens.

(b) A SUPPORTED PATH. Opcodes BG(9)/POLL(10)/KILL(11) have always implemented background jobs but were NEVER EXPORTED as MCP tools -- verified: 46 tools listed, none of them bg/poll/kill. So MCP and agent clients had no supported way to run a long job at all, which is why the warning could not simply say 'use bg'. Added a consolidated `background` tool (action enum start/poll/kill) per the repository's stated convention, mapping to those three opcodes. Verified end-to-end that a `background` job survives a later `exec` call.

Verification: cargo test 2393 passed / 0 failed; cargo fmt and clippy -D warnings clean; 4 new pytest cases pass; full pytest running. Mutation-checked: disabling the probe fails the warn test, and changing rsplit_once to split_once fails the parser test.

### Relevant Code / Diff
diff --git a/src/managed_process.rs b/src/managed_process.rs
@@ struct ManagedChild
 pub struct ManagedChild {
     child: Child,
     #[cfg(unix)]
     process_group: Option<i32>,
+    /// A descendant was still running when the group was retired (#1612).
+    /// Recorded at settlement because the SIGKILL that follows erases the
+    /// evidence: afterwards there is nothing left to observe.
+    retired_descendants: bool,
 }

@@ impl ManagedChild
+    pub fn retired_descendants(&self) -> bool {
+        self.retired_descendants
+    }
+
+    /// Does the owned group still hold a process that is *executing*?
+    ///
+    /// Two steps on purpose. `kill(-group, 0)` delivers nothing and only
+    /// error-checks, so it is one cheap syscall and answers "empty" for the
+    /// overwhelming majority of calls, which leave no descendant at all. But a
+    /// zombie still answers it while no longer running any code, so a bare
+    /// signal probe would report a background job that *completed* as one this
+    /// call destroyed -- precisely the false confidence #1612 is about. Only
+    /// when something answers do we pay for /proc to tell the two apart.
+    #[cfg(unix)]
+    fn group_has_running_member(&self, group: i32) -> bool {
+        // SAFETY: signal 0 performs error checking only and delivers no signal;
+        // the negative pid addresses the group created at spawn.
+        if unsafe { libc::kill(-group, 0) } != 0 {
+            return false;
+        }
+        #[cfg(target_os = "linux")]
+        {
+            linux_group_has_running_member(group)
+        }
+        #[cfg(not(target_os = "linux"))]
+        {
+            true
+        }
+    }

@@ fn finish_group
             if let Some(group) = self.process_group {
+                // Probe before the kill: every settle path reaps the leader
+                // first, so a running group member here is a descendant that
+                // this SIGKILL is about to destroy (#1612).
+                if self.group_has_running_member(group) {
+                    self.retired_descendants = true;
+                }
                 let _ = self.signal_group(kill_signal());
                 live_groups().retain(|live| *live != group);
                 self.process_group = None;
             }

@@ new free function
+/// Is any process in `group` executing code, ignoring zombies?
+#[cfg(target_os = "linux")]
+fn linux_group_has_running_member(group: i32) -> bool {
+    let Ok(entries) = std::fs::read_dir("/proc") else {
+        return true;
+    };
+    for entry in entries.flatten() {
+        let name = entry.file_name();
+        if name.to_str().and_then(|s| s.parse::<i32>().ok()).is_none() {
+            continue;
+        }
+        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
+            continue;
+        };
+        if let Some((pgrp, state)) = stat_group_and_state(&stat) {
+            if pgrp == group && state != 'Z' {
+                return true;
+            }
+        }
+    }
+    false
+}
+
+/// Split on the LAST `') '`, never on whitespace or the first parenthesis: the
+/// second field is the executable name, wrapped in parentheses, and it may
+/// itself contain spaces and parentheses.
+#[cfg(target_os = "linux")]
+fn stat_group_and_state(stat: &str) -> Option<(i32, char)> {
+    let (_, rest) = stat.rsplit_once(") ")?;
+    let mut fields = rest.split_whitespace();
+    let state = fields.next()?.chars().next()?;
+    let _ppid = fields.next()?;
+    let pgrp = fields.next()?.parse().ok()?;
+    Some((pgrp, state))
+}

@@ struct ManagedOutput
     pub timed_out: bool,
+    /// A descendant was still running when this call settled, and the owned
+    /// process group was SIGKILLed with it (#1612).
+    pub retired_descendants: bool,
 }
@@ ManagedOutput construction
             timed_out,
+            retired_descendants: child.retired_descendants(),
         },

diff --git a/src/ops/exec_ops.rs b/src/ops/exec_ops.rs
@@ filtered success return
             }
+            note_retired_descendants(&mut resp, output.retired_descendants);
             return Response::ok(resp)
@@ unfiltered success return
     }
+    note_retired_descendants(&mut resp, output.retired_descendants);
     Response::ok(resp)
 }
+
+/// Report a background job this call destroyed (#1612).
+///
+/// One helper, called from both success paths. The filtered and unfiltered
+/// branches return separately, and a note added to only one of them would be
+/// absent exactly when output filtering is on, which is the default.
+fn note_retired_descendants(resp: &mut serde_json::Value, retired: bool) {
+    if !retired {
+        return;
+    }
+    resp["retired_descendants"] = json!(true);
+    resp["warn"] = json!(concat!(
+        "this command left a running background process, which was killed when ",
+        "the call returned: exec owns its child's process group for the duration ",
+        "of the call only. Detaching with `nohup`, `&` or `disown` does not ",
+        "survive it. Use the `background` tool to start a job that outlives the ",
+        "call, then poll it",
+    ));
+}

diff --git a/src/tools.rs b/src/tools.rs
@@ new ToolDef before snapshot
+        ToolDef {
+            name: "background",
+            tier: ToolTier::Terse,
+            schema: json!({
+                "type": "object",
+                "properties": {
+                    "action": {"type": "string", "enum": ["start", "poll", "kill"]},
+                    "command": {"type": "string"},
+                    "args": {"type": "array", "items": {"type": "string"}},
+                    "cwd": {"type": "string"},
+                    "pid": {"type": "integer"}
+                },
+                "required": ["action"]
+            }),
+            to_request: Some(|args| {
+                let action = get_str(args, "action")
+                    .ok_or_else(|| "background requires 'action'".to_string())?;
+                match action.as_str() {
+                    "start" => {
+                        let command = get_str(args, "command").ok_or_else(|| {
+                            "background start requires 'command'".to_string()
+                        })?;
+                        Ok(Request::Single(Op {
+                            c: protocol::op::BG,
+                            s: Some(command),
+                            a: get_str_array(args, "args"),
+                            q: get_str(args, "cwd"),
+                            ..Default::default()
+                        }))
+                    }
+                    "poll" | "kill" => {
+                        let pid = args.get("pid").and_then(|v| v.as_i64()).ok_or_else(|| {
+                            format!("background {action} requires 'pid'")
+                        })?;
+                        let opcode = if action == "poll" {
+                            protocol::op::POLL
+                        } else {
+                            protocol::op::KILL
+                        };
+                        Ok(Request::Single(Op { c: opcode, n: Some(pid), ..Default::default() }))
+                    }
+                    _ => Err(format!("unknown background action: {action}")),
+                }
+            }),
+            context_check: None,
+        },

diff --git a/src/tool_descriptions.rs b/src/tool_descriptions.rs
-pub(crate) const DEFAULT_PARAMETER_DESCRIPTION_COUNT: usize = 157;
+pub(crate) const DEFAULT_PARAMETER_DESCRIPTION_COUNT: usize = 162;

diff --git a/prompts/tool_descriptions.toml b/prompts/tool_descriptions.toml
+[background]
+full = """Run a command that outlives the call. Actions: start (returns pid), poll (running/exit plus output tail), kill. Use this for anything long: `exec` owns its child's process group and kills it when the call returns, so `nohup`, `&` and `disown` inside `exec` do not survive."""
+terse = """Long-running jobs that outlive the call: start, poll, kill. `exec` cannot (it kills its process group on return)."""
+
+[background.parameters]
+action = "start, poll or kill"
+command = "start: the program to run"
+args = "start: arguments"
+cwd = "start: working directory, default session cwd"
+pid = "poll/kill: the pid returned by start"

diff --git a/tests/test_exec.py b/tests/test_exec.py
+def test_exec_reports_a_background_process_it_killed(daimonos):
+    result = daimonos.call_tool("exec", {
+        "command": "bash",
+        "args": ["-c", "nohup sleep 30 >/dev/null 2>&1 </dev/null & echo pid=$!"],
+    })
+    content = json.loads(result["content"][0]["text"])
+    assert content["exit"] == 0
+    assert content["retired_descendants"] is True, content
+    assert "background" in content["warn"], content["warn"]
+
+def test_exec_stays_quiet_when_it_kills_nothing(daimonos):
+    result = daimonos.call_tool("exec", {"command": "echo", "args": ["plain"]})
+    content = json.loads(result["content"][0]["text"])
+    assert "retired_descendants" not in content, content
+
+def test_background_job_outlives_the_call_that_started_it(daimonos):
+    started = daimonos.call_tool("background", {"action": "start", "command": "bash",
+        "args": ["-c", "sleep 2; echo survived > marker.txt"]})
+    pid = json.loads(started["content"][0]["text"])["pid"]
+    waited = daimonos.call_tool("exec", {"command": "bash",
+        "args": ["-c", "sleep 4; cat marker.txt 2>/dev/null || echo NO_MARKER"]})
+    assert json.loads(waited["content"][0]["text"])["out"] == "survived"
+    polled = daimonos.call_tool("background", {"action": "poll", "pid": pid})
+    assert json.loads(polled["content"][0]["text"])["running"] is False
+
+def test_background_kill_stops_a_running_job(daimonos):
+    started = daimonos.call_tool("background", {"action": "start", "command": "sleep", "args": ["60"]})
+    pid = json.loads(started["content"][0]["text"])["pid"]
+    killed = daimonos.call_tool("background", {"action": "kill", "pid": pid})
+    assert json.loads(killed["content"][0]["text"])["ok"] is True
+    gone = daimonos.call_tool("background", {"action": "poll", "pid": pid})
+    assert gone.get("isError") is True, gone
+    assert "no process with pid" in gone["content"][0]["text"], gone

@@ src/managed_process.rs tests
+    #[cfg(target_os = "linux")]
+    #[test]
+    fn stat_parse_reads_group_and_state_past_an_awkward_name() {
+        assert_eq!(stat_group_and_state("42 (bash) S 1 7 7 0 -1 4194304"), Some((7, 'S')));
+        assert_eq!(stat_group_and_state("43 (sleep) Z 1 7 7 0 -1 0"), Some((7, 'Z')));
+        assert_eq!(stat_group_and_state("44 (odd ) name) R 1 99 99 0 -1 0"), Some((99, 'R')));
+        assert_eq!(stat_group_and_state("garbage with no parens"), None);
+    }
+
+    #[cfg(unix)]
+    #[tokio::test]
+    async fn a_settled_call_reports_the_descendants_it_retired() {
+        let mut command = Command::new("sh");
+        command.args(["-c", "sleep 30 &"]);
+        command.stdin(Stdio::null());
+        let mut child = ManagedChild::spawn(&mut command).unwrap();
+        let status = child.wait().await.unwrap();
+        assert!(status.success());
+        assert!(child.retired_descendants());
+    }
+
+    #[cfg(unix)]
+    #[tokio::test]
+    async fn a_call_that_leaves_nothing_reports_no_retirement() {
+        let mut command = Command::new("sh");
+        command.args(["-c", "exit 0"]);
+        command.stdin(Stdio::null());
+        let mut child = ManagedChild::spawn(&mut command).unwrap();
+        child.wait().await.unwrap();
+        assert!(!child.retired_descendants());
+    }
+
+    #[cfg(unix)]
+    #[tokio::test]
+    async fn a_finished_background_job_is_not_reported_as_retired() {
+        let mut command = Command::new("sh");
+        command.args(["-c", "true & wait"]);
+        command.stdin(Stdio::null());
+        let mut child = ManagedChild::spawn(&mut command).unwrap();
+        child.wait().await.unwrap();
+        assert!(!child.retired_descendants());
+    }


### Known Concerns
1. The two-step probe has a benign race: a descendant could exit between the probe and the SIGKILL, so the warning would say work was destroyed that in fact finished on its own. I judged the message defensible because it states what was true at settlement, but the wording may overclaim.
2. My zombie-discrimination integration test was NOT genuinely exercising the /proc path -- mutation testing proved both integration tests still pass with the refinement removed, because `sh -c 'true & wait'` reaps its child and leaves an empty group. I could not create a zombie deterministically, so I covered the fragile part (the stat parse) as a pure unit test instead and left the integration tests as they are. That means the zombie EXCLUSION itself is argued, not demonstrated.
3. On non-Linux unix the probe returns true whenever kill(-group,0) succeeds, so a zombie yields a false 'we killed your job' warning on Darwin. Deliberate (silence is the bug being fixed) but it is a per-platform behaviour difference.
4. `linux_group_has_running_member` returns true when /proc cannot be read. That is a fail-loud default, but it means an unreadable /proc produces a warning on every single exec call.
5. The /proc scan runs inside `finish_group`, which is also called from `Drop`. It does blocking filesystem IO in a Drop impl on an async runtime. It only runs when the cheap probe says something is alive, but it is still blocking IO on a drop path.
6. I added `background` with start/poll/kill but no `list`, because no LIST opcode exists and I did not want to add an opcode. An agent that loses a pid cannot enumerate its own jobs.
7. I bumped DEFAULT_PARAMETER_DESCRIPTION_COUNT 157->162. Its doc says intentional additions update it, but it is a tripwire and I want the increment confirmed as legitimate rather than papered over.

### Specific Questions for Reviewer
1. Is recording the probe result inside `finish_group` correct, given it is called from `Drop` as well as the settle paths? Should the Drop path skip the /proc scan entirely, since nobody can read the flag from a dropped child?
2. Does `exec`'s timeout path (which returns err(6)) and `terminate()` (which TERMs before finish_group) mean a timed-out command with live descendants reports nothing? I believe so, and did not change it -- is that an acceptable gap?
3. Is `retired_descendants` plus a long prose `warn` the right response shape for a repository whose convention is compact single-letter-ish keys, or should the prose live in the tool description only?
4. Is exposing BG/POLL/KILL as one consolidated tool the right call versus leaving them daemon-only, given it widens the MCP attack surface with process spawning that outlives a call?

<!-- event id="round1-reviewer-response" -->
## Review Response — Round 1
**Position:** PARTIAL

### Blocking Concerns
B1. The /proc scan runs inside `finish_group`, which `Drop for ManagedChild` calls. Two things are wrong with that. First, it is blocking filesystem IO (a readdir plus a read per pid, hundreds of files) executed from a Drop impl on a tokio runtime, on exactly the paths where latency matters: cancellation, client disconnect, and the #1544 shutdown sweep that retires every live group in turn. Second, and worse, the flag it computes on that path can never be read by anyone -- the struct is being destroyed, and `ManagedOutput` only ever reads it from the `wait()`/`terminate()` settle paths. So the expensive branch is pure waste precisely where it hurts, to populate a field nobody can observe. The probe must not run when nothing will read it.
B2. On non-Linux unix the probe returns `true` for ANY member that answers `kill(-group, 0)`, zombies included. `release.yml` builds Darwin targets, so two of five shipped binaries will attach `retired_descendants: true` and a 'your background process was killed' warning to ordinary commands that happen to leave a transient zombie in the group -- for example any `sh -c 'cmd & wait'`. That is a false accusation on a success path, which is the same class of wrong answer this task exists to remove, merely inverted. There is no test for the non-Linux path because the suite only runs on Linux, so nothing would catch it. Either narrow the fallback or state plainly in the code why a false positive is acceptable there; shipping it silently is not.

### Non-Blocking Suggestions
S1. `terminate()` sends SIGTERM, waits out the grace period, then calls `finish_group`. By then a well-behaved descendant has already exited on the TERM, so the probe sees an empty group and the timeout path reports nothing -- a timed-out command that was killed along with its background job still says nothing about it. Since exec's timeout path returns err(6) and never reaches the warning helper, this is currently moot, but the asymmetry should at least be recorded so a later change to the timeout response does not quietly inherit it.
S2. `background` has no `list` action, so an agent that loses a pid between turns cannot enumerate its own jobs and has no way to reach `poll` or `kill`. Session state already holds `bg_processes`, so this is a missing opcode rather than missing information. Worth filing rather than fixing here.
S3. The `warn` text instructs the model to use the `background` tool, but under an explicit `--tool-allowlist` that excludes it the advice is unfollowable, and the model will have no way to tell. Minor, but the wording could name the mechanism rather than promise the tool.

**Verdict:** REVISE

<!-- event id="round1-worker-rebuttal" artifact path="1612-exec-retired-descendants/artifacts/round-1-rebuttal.diff" sha256="1023408625e7b742b88d80afda134139177da2d5b70c7eab83946c5e68c1fc5c" -->
## Rebuttal — Round 1
**Position:** AGREE

### Responses to Blocking Concerns
Re B1: ACCEPT — Correct on both counts, and the second is the decisive one: the Drop path computed a value nobody could read. Split `finish_group` into two. `settle_group()` probes and then retires; `finish_group()` only retires. `wait()`, `try_wait()` and both branches of `terminate()` now call `settle_group()`; `Drop` still calls `finish_group()` and so never touches /proc. The doc comment states why they are separate, naming the three latency-sensitive paths (cancellation, client disconnect, the #1544 shutdown sweep) so the next person does not re-merge them. No new observable surface to test: a dropped struct's flag is unreadable by definition, so the guarantee is that Drop still retires the group, which the pre-existing drop test covers, plus the three settle tests that still pass.
Re B2: ACCEPT — Accepted, and I had the trade-off backwards. I wrote 'reporting the retirement is the lesser error', but returning `true` from a check that cannot distinguish a runner from a zombie is a confident claim derived from an undeterminable probe -- exactly what `.cursor/rules/fail-closed-fallbacks.mdc` forbids, which I wrote in this same repository two days ago. Silence on Darwin is the behaviour those platforms already had; a false 'your background process was killed' on a successful `cmd & wait` would be new and wrong, and would train agents to ignore the field. The non-Linux arm now returns `false` with a comment explaining that it declines to answer rather than guess, and naming the rule. Linux, the primary target, answers accurately.

### Revised Code / Diff
diff --git a/src/managed_process.rs b/src/managed_process.rs
@@ impl ManagedChild -- B1: probe only where it can be read
     pub async fn wait(&mut self) -> io::Result<ExitStatus> {
         let status = self.child.wait().await?;
-        self.finish_group();
+        self.settle_group();
         Ok(status)
     }

     pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
         let status = self.child.try_wait()?;
         if status.is_some() {
-            self.finish_group();
+            self.settle_group();
         }
         Ok(status)
     }

@@ terminate(): both settle branches
                 let _ = self.signal_group(kill_signal());
-                self.finish_group();
+                self.settle_group();
                 Ok(status)
             }
             Err(_) => {
                 self.signal_group(kill_signal())?;
                 let status = self.child.wait().await?;
-                self.finish_group();
+                self.settle_group();
                 Ok(status)
             }

@@ new method, above finish_group
+    /// Retire the group on a settle path, first recording what it destroyed.
+    ///
+    /// Separate from [`Self::finish_group`] on purpose. `Drop` also retires the
+    /// group, but nothing can read a flag off a struct being destroyed, and the
+    /// probe is blocking filesystem IO: running it there would spend a /proc
+    /// walk per child on exactly the latency-sensitive paths -- cancellation,
+    /// client disconnect, and the #1544 shutdown sweep -- to compute a value no
+    /// caller can observe. Only the settle paths, whose status reaches a
+    /// `ManagedOutput`, probe (#1612).
+    fn settle_group(&mut self) {
+        #[cfg(unix)]
+        {
+            // Probe before the kill: every settle path reaps the leader first,
+            // so a running group member here is a descendant that the SIGKILL
+            // in `finish_group` is about to destroy.
+            if let Some(group) = self.process_group {
+                if self.group_has_running_member(group) {
+                    self.retired_descendants = true;
+                }
+            }
+        }
+        self.finish_group();
+    }
+
     fn finish_group(&mut self) {
         #[cfg(unix)]
         {
             if let Some(group) = self.process_group {
-                // Probe before the kill: every settle path reaps the leader
-                // first, so a running group member here is a descendant that
-                // this SIGKILL is about to destroy (#1612).
-                if self.group_has_running_member(group) {
-                    self.retired_descendants = true;
-                }
                 let _ = self.signal_group(kill_signal());
                 live_groups().retain(|live| *live != group);
                 self.process_group = None;
             }
         }
     }

@@ group_has_running_member -- B2: decline rather than guess
-        // Without /proc a zombie cannot be told from a runner. Reporting the
-        // retirement is the lesser error: the alternative is the silence this
-        // fixes.
-        #[cfg(not(target_os = "linux"))]
-        {
-            true
-        }
+        // Elsewhere, decline to answer rather than guess. A signal probe cannot
+        // tell a runner from a zombie, so returning `true` here would attach "a
+        // background process was killed" to any ordinary `cmd & wait` that left
+        // a transient zombie in the group -- a confident claim derived from an
+        // undeterminable check, which is the failure mode
+        // `.cursor/rules/fail-closed-fallbacks.mdc` exists to forbid, merely
+        // inverted. Reporting nothing is the behaviour these platforms already
+        // had; accusing a successful call would be new and wrong.
+        #[cfg(not(target_os = "linux"))]
+        {
+            false
+        }

Unchanged from round 1: the exec response helper called from both success
paths, the `background` ToolDef and its descriptions, the parameter-count
bump, and all seven tests.

Re-verified after these edits: cargo fmt clean, clippy -D warnings clean, and
the three settle tests plus the stat parser test pass. Full cargo test and
pytest re-running, since the earlier pytest run was against the pre-fix tree.

### New Points
R1. On S1 (the timeout asymmetry): accepted as analysis, not fixed. `terminate()` now calls `settle_group()`, so the probe does run there, but after SIGTERM plus the grace period a well-behaved descendant has already exited and the group reads empty. Since exec's timeout path returns err(6) before reaching the warning helper, nothing observable changes today. I have left it alone rather than reshape the timeout response in a bug fix, and will record the asymmetry on the task so a later change to that response does not inherit it silently.
R2. On S2 (`background` has no `list`): agreed and deliberately out of scope. Session state holds `bg_processes`, so the information exists, but exposing it needs a new opcode in three places (`protocol::op`, the `ops/mod.rs` dispatcher, `ops/schema.rs`), which is a feature rather than part of this fix. Filing it as its own task.
R3. On S3 (the warning naming a tool an allowlist may exclude): acknowledged, not changed. `background` is Terse-tier and exposed by default, so the advice is followable in every default configuration; under an explicit `--tool-allowlist` that omits it the model would get `tool_not_allowed` on the attempt, which is itself a clear answer. Rewording the message to describe a mechanism instead of naming the tool would cost the actionable part, which is the whole point of the warning.

**Requesting:** RE-REVIEW

<!-- event id="round2-generated-review" reviewer.model="claude-opus-4.6" reviewer.provider="anthropic" reviewer.validation_attempts="1" -->
## Review Response — Round 2
**Position:** AGREE

### Blocking Concerns
None.

### Non-Blocking Suggestions
None.

### Responses to Prior Points
Re B1: The split into `settle_group()` (probe + retire, called from wait/try_wait/terminate) and `finish_group()` (retire only, called from Drop) is exactly the right decomposition. The doc comment on `settle_group` names the three latency-sensitive Drop paths and explains why they must not probe -- this is clear enough that a future maintainer won't re-merge them. Satisfied.
Re B2: Returning `false` on non-Linux is the correct choice, and the comment citing the repository's own `fail-closed-fallbacks.mdc` rule is a strong justification that will survive future review. The behaviour on Darwin is now identical to what shipped before this PR (silence), so there is no regression. Satisfied.
Re R1: Agreed. Recording the asymmetry on the task is the right level of action for a bug-fix PR; reshaping the timeout response would be scope creep. No objection.
Re R2: Agreed. A `list` opcode touches three files and is clearly a feature. Filing it separately is correct.
Re R3: Fair enough. The `tool_not_allowed` error is itself a clear signal, and softening the warning to avoid naming the tool would reduce its actionability in the default (and overwhelmingly common) configuration. No objection.
B1: resolved
B2: resolved

**Verdict:** APPROVE
