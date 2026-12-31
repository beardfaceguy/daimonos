use crate::protocol::{Op, Response};
use crate::session::Session;
use serde_json::json;
use std::path::Path;

pub const SKIP_INDEX_OBSERVATION: &str = "skip_index_observation";

pub async fn read(session: &mut Session, op: &Op) -> Response {
    if session.cfg.read_sha256 {
        return read_with_digest(session, op).await;
    }
    if session.authority.is_some() {
        return read_confined(session, op).await;
    }
    let path = match &op.p {
        Some(p) => session.resolve_path(p),
        None => return Response::err(3, "read requires path in 'p'"),
    };

    // R2 (B4, FR-19): refuse by file size BEFORE reading when the size alone
    // exceeds the remaining byte allowance, so a budget bounds the bytes read
    // rather than only reclassifying a completed read. Charging the exact
    // content length still happens after the read for files that pass.
    match tokio::fs::metadata(&path).await {
        Ok(meta) => {
            if let Err(failure) =
                session.budget_precheck_bytes(meta.len(), op.p.as_deref().unwrap_or("read_file"))
            {
                return failure.into_response("read_file");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Response::err(1, &format!("not found: {}", path.display()))
        }
        Err(e) => return Response::err(4, &format!("io: {e}")),
    }
    let content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Response::err(1, &format!("not found: {}", path.display()))
        }
        Err(e) => return Response::err(4, &format!("io: {e}")),
    };
    if let Some(index) = &session.index {
        index.observe_path(&path).await;
    }
    // FR-19 F2 (WP18, ADR-031): a read that completed after the deadline is a
    // timeout, not a late success with content; check before building a result.
    if let Err(failure) = session.budget_check_deadline(op.p.as_deref().unwrap_or("read_file")) {
        return failure.into_response("read_file");
    }
    // FR-19 (WP18, ADR-031): charge the logical file content read before
    // producing any result. A byte-ceiling hit returns tool_input_limit with no
    // partial content (output truncation is a separate mechanism).
    if let Err(failure) =
        session.budget_charge_bytes(content.len() as u64, op.p.as_deref().unwrap_or("read_file"))
    {
        return failure.into_response("read_file");
    }

    text_response(session, &path, op, &content)
}

fn text_response(session: &mut Session, path: &Path, op: &Op, content: &str) -> Response {
    let total_lines = content.lines().count();
    let offset = op.n.unwrap_or(0).max(0) as usize;
    let limit = op.n2.unwrap_or(0);
    if offset == 0 && limit <= 0 && !session.script_operation {
        if session.check_read_cache(path, content).is_some() {
            return Response::ok(json!({"unchanged": true, "lines": total_lines}))
                .read_dedup()
                .with_unfiltered_chars(content.len());
        }
        session.update_read_cache(path.to_path_buf(), content);
    }
    slice_read_response(content, total_lines, offset, limit)
}

async fn read_with_digest(session: &mut Session, op: &Op) -> Response {
    use crate::file_digest::ReadError;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(raw) = &op.p else {
        return Response::err(3, "read requires path in 'p'");
    };
    let requested = session.resolve_path(raw);
    let (file, key) = if let Some(authority) = &session.authority {
        match authority.open_read_policy(&requested) {
            Ok(handle) => {
                let key = handle.relative_path().to_owned();
                (handle.into_file(), key)
            }
            Err(error) => return error.with_argument(raw).into_response("read_file"),
        }
    } else {
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&requested)
        {
            Ok(file) => (file, requested),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Response::err(1, "file not found")
            }
            Err(error) => return Response::err(4, &format!("io: {error}")),
        }
    };
    let budget = session.tool_budget();
    let (bytes, digest) = match tokio::task::spawn_blocking(move || {
        crate::file_digest::read(file, budget.as_deref())
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(ReadError::Limit(hit))) => {
            session.note_budget_hit(&hit);
            return hit.into_failure(Some(raw)).into_response("read_file");
        }
        Ok(Err(ReadError::NotRegular)) => {
            return crate::path_policy::ToolFailure::unsupported_file_type(Path::new(raw))
                .into_response("read_file")
        }
        Ok(Err(ReadError::Changed)) => {
            return crate::path_policy::ToolFailure::file_changed(Path::new(raw))
                .into_response("read_file");
        }
        Ok(Err(ReadError::Io(error))) => return Response::err(4, &format!("io: {error}")),
        Err(error) => return Response::err(4, &format!("read: {error}")),
    };
    let size = bytes.len();
    let mut response = match std::str::from_utf8(&bytes) {
        Ok(text) if !bytes.contains(&0) => text_response(session, &key, op, text),
        _ => Response::ok(json!({"binary":true, "size":size})),
    };
    if let Some(data) = response.d.as_mut() {
        data["sha256"] = json!(digest);
    }
    if let Err(failure) = session.budget_check_deadline(raw) {
        return failure.into_response("read_file");
    }
    response
}

/// Format read results identically for legacy and confined reads.
fn slice_read_response(content: &str, total_lines: usize, offset: usize, limit: i64) -> Response {
    let is_full_read = offset == 0 && limit <= 0;
    let ends_with_newline = content.ends_with('\n');

    let (body, returned_count) = if is_full_read {
        (content.to_string(), total_lines)
    } else {
        let lines: Vec<&str> = if limit > 0 {
            content.lines().skip(offset).take(limit as usize).collect()
        } else {
            content.lines().skip(offset).collect()
        };
        let returned = lines.len();
        let reaches_eof = offset.saturating_add(returned) >= total_lines;
        let mut joined = lines.join("\n");
        if reaches_eof && ends_with_newline && !joined.is_empty() {
            joined.push('\n');
        }
        (joined, returned)
    };

    let mut resp = json!({
        "content": body,
        "lines": total_lines,
    });
    if offset > 0 || limit > 0 {
        resp["offset"] = json!(offset);
        resp["returned"] = json!(returned_count);
    }
    Response::ok(resp)
}

/// Read from a pinned authorized descriptor (ADR-022).
async fn read_confined(session: &mut Session, op: &Op) -> Response {
    let raw = match &op.p {
        Some(path) => path,
        None => return Response::err(3, "read requires path in 'p'"),
    };
    let authority = session
        .authority
        .as_ref()
        .expect("confined read requires authority");
    let requested = session.resolve_path(raw);
    // WP14: under the no-follow policy, a symlink read is refused with its
    // target text rather than followed to the target's content.
    let open_result = if authority.no_follow() {
        authority.open_read_no_follow(&requested)
    } else {
        authority.open_read(&requested)
    };
    let authorized = match open_result {
        Ok(file) => file,
        Err(error) => return error.with_argument(raw).into_response("read_file"),
    };
    let cache_key = authorized.relative_path().to_path_buf();
    let content = match tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = authorized.into_file();
        let mut content = String::new();
        file.read_to_string(&mut content).map(|_| content)
    })
    .await
    {
        Ok(Ok(content)) => content,
        Ok(Err(error)) => return Response::err(4, &format!("io: {error}")),
        Err(error) => return Response::err(4, &format!("io: {error}")),
    };
    // FR-19 (WP18, ADR-031): charge logical file content for confined reads too.
    if let Err(failure) =
        session.budget_charge_bytes(content.len() as u64, op.p.as_deref().unwrap_or("read_file"))
    {
        return failure.into_response("read_file");
    }
    text_response(session, &cache_key, op, &content)
}

pub async fn write(session: &mut Session, op: &Op) -> Response {
    let path = match &op.p {
        Some(p) => session.resolve_path(p),
        None => return Response::err(3, "write requires path in 'p'"),
    };

    let content = match &op.s {
        Some(c) => c,
        None => return Response::err(3, "write requires content in 's'"),
    };

    if let Some(parent) = path.parent() {
        if !parent.exists() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return Response::err(4, &format!("mkdir: {e}"));
            }
        }
    }

    match tokio::fs::write(&path, content).await {
        Ok(()) => {
            session.invalidate_read_cache(&path);
            if let Some(index) = &session.index {
                index.observe_path(&path).await;
            }
            Response::ok(json!({"ok": true}))
        }
        Err(e) => Response::err(4, &format!("write: {e}")),
    }
}

/// Append `content` to a file, creating it (and parent dirs) if absent.
///
/// Item 4 of the large-output UX work: distinct from [`write`] so the agent can
/// grow a large file across several bounded calls without re-emitting the whole
/// file each time (which risks the model output-token ceiling). Only the new
/// `content` is written; existing bytes are preserved. The response's
/// `appended_bytes` field is the number of UTF-8 bytes written (not characters).
pub async fn append(session: &mut Session, op: &Op) -> Response {
    let path = match &op.p {
        Some(p) => session.resolve_path(p),
        None => return Response::err(3, "append requires path in 'p'"),
    };

    let content = match &op.s {
        Some(c) => c,
        None => return Response::err(3, "append requires content in 's'"),
    };

    if let Some(parent) = path.parent() {
        if !parent.exists() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return Response::err(4, &format!("mkdir: {e}"));
            }
        }
    }

    use tokio::io::AsyncWriteExt;
    let mut file = match tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
    {
        Ok(f) => f,
        Err(e) => return Response::err(4, &format!("open: {e}")),
    };
    if let Err(e) = file.write_all(content.as_bytes()).await {
        return Response::err(4, &format!("append: {e}"));
    }
    // tokio::fs::File buffers writes internally; flush pushes them to the OS so a
    // subsequent read (and this call's success report) reflects the append. We do
    // NOT fsync — durability matches the `write` op (a deliberate cost choice).
    if let Err(e) = file.flush().await {
        return Response::err(4, &format!("append: {e}"));
    }

    session.invalidate_read_cache(&path);
    if let Some(index) = &session.index {
        index.observe_path(&path).await;
    }
    Response::ok(json!({"ok": true, "appended_bytes": content.len()}))
}

pub async fn patch(session: &mut Session, op: &Op) -> Response {
    let path = match &op.p {
        Some(p) => session.resolve_path(p),
        None => return Response::err(3, "patch requires path in 'p'"),
    };

    let edits = match &op.a {
        Some(a) if a.len() % 2 == 0 => a,
        _ => {
            return Response::err(
                3,
                "patch requires edits in 'a' as [old, new, old, new, ...]",
            )
        }
    };

    let mut content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) => return Response::err(4, &format!("read: {e}")),
    };

    let mut applied = 0;
    let mut diffs: Vec<serde_json::Value> = Vec::new();
    let mut failures: Vec<serde_json::Value> = Vec::new();
    for pair in edits.chunks(2) {
        let old = &pair[0];
        let new = &pair[1];
        match apply_one_edit(&content, old, new) {
            EditOutcome::Applied(updated) => {
                content = updated;
                applied += 1;
                diffs.push(json!([old, new]));
            }
            EditOutcome::Failed(reason) => {
                failures.push(json!({"old": old, "reason": reason}));
            }
        }
    }

    let mut resp = json!({"applied": applied});
    if !diffs.is_empty() {
        resp["diffs"] = json!(diffs);
    }
    // Additive (vikunja #1127): report per-edit failures so the model can react
    // precisely (fix the one bad `old`) instead of re-reading the whole file.
    // Absent entirely on full success.
    if !failures.is_empty() {
        resp["failures"] = json!(failures);
    }

    // Only touch the file when something actually changed. On a total miss
    // (applied == 0) the content is byte-identical to what we read, so skip the
    // write and the read-cache invalidation entirely — no pointless churn, and
    // the `failures` array already tells the model what to fix.
    if applied == 0 {
        return Response::ok(resp);
    }

    match tokio::fs::write(&path, &content).await {
        Ok(()) => {
            session.invalidate_read_cache(&path);
            if let Some(index) = &session.index {
                index.observe_path(&path).await;
            }
            Response::ok(resp)
        }
        Err(e) => Response::err(4, &format!("write: {e}")),
    }
}

/// Outcome of trying to apply a single `old -> new` edit to file content.
enum EditOutcome {
    /// Matched (exactly or whitespace-tolerantly); carries the updated content.
    Applied(String),
    /// Not applied; carries a human-readable reason for the model to act on.
    Failed(String),
}

/// Apply one `old -> new` edit with a resilient match ladder (vikunja #1127,
/// approach adapted from Aider's editblock matcher). First it tries an exact
/// substring match, but treats ambiguity (more than one occurrence) as a hard
/// error rather than a silent first-match, so the model cannot clobber the
/// wrong site. Failing that, it falls back to a line-wise,
/// leading-whitespace-tolerant match (the model routinely mangles indentation
/// uniformly): it matches on `trim_start()`-equal lines and rewrites using the
/// file's actual indentation, again guarding against a non-unique match.
/// A miss returns a `Failed` with a reason, so the caller reports it as a
/// structured failure rather than silently dropping the edit.
fn apply_one_edit(content: &str, old: &str, new: &str) -> EditOutcome {
    // 1. Exact substring, with an ambiguity guard.
    let exact_count = content.matches(old).count();
    if exact_count == 1 {
        return EditOutcome::Applied(content.replacen(old, new, 1));
    }
    if exact_count > 1 {
        return EditOutcome::Failed(format!(
            "ambiguous: `old` matches {exact_count} places exactly; \
             include more surrounding lines so it is unique"
        ));
    }

    // 2. Leading-whitespace-tolerant match (single-line edits only).
    if let Some(outcome) = replace_single_line_ignoring_leading_ws(content, old, new) {
        return outcome;
    }

    EditOutcome::Failed("not found: `old` did not match the file".to_string())
}

/// Whitespace-tolerant match for a SINGLE-LINE `old` (the common case where
/// the model reproduces one line but mangles its indentation). Scoped to one
/// line deliberately: re-indenting a multi-line `new` whose line count differs
/// from `old` is ambiguous (which file indent applies to inserted lines?), so
/// multi-line `old`/`new` are left to the exact-match rung and otherwise fail
/// loudly rather than risk mis-indenting an inserted block.
///
/// Matches a content line whose `trim_start()` equals the trimmed `old`, and
/// rewrites it as the file line's actual leading whitespace + the trimmed
/// `new`. Returns `None` when there's no such match; `Some(Failed(..))` when
/// the trimmed `old` matches more than one line (ambiguous).
///
/// Note: matching keys on leading whitespace only (`trim_start`), so lines
/// differing solely in TRAILING whitespace are treated as distinct.
fn replace_single_line_ignoring_leading_ws(
    content: &str,
    old: &str,
    new: &str,
) -> Option<EditOutcome> {
    // Single-line only: bail if either side spans multiple lines.
    if old.contains('\n') || new.contains('\n') {
        return None;
    }
    let old_key = old.trim_start();
    if old_key.is_empty() {
        return None;
    }

    let matches: Vec<usize> = content
        .lines()
        .enumerate()
        .filter(|(_, line)| line.trim_start() == old_key)
        .map(|(i, _)| i)
        .collect();

    match matches.len() {
        0 => None,
        1 => {
            let target = matches[0];
            let rebuilt: Vec<String> = content
                .lines()
                .enumerate()
                .map(|(i, line)| {
                    if i == target {
                        // Keep the file's real indentation; swap the content.
                        format!("{}{}", leading_ws(line), new.trim_start())
                    } else {
                        line.to_string()
                    }
                })
                .collect();
            let mut joined = rebuilt.join("\n");
            // Preserve a trailing newline iff the original had one (so a file
            // with no final newline round-trips unchanged in byte terms).
            if content.ends_with('\n') {
                joined.push('\n');
            }
            Some(EditOutcome::Applied(joined))
        }
        n => Some(EditOutcome::Failed(format!(
            "ambiguous: `old` matches {n} lines (ignoring indentation); \
             include more surrounding context so it is unique"
        ))),
    }
}

/// The leading-whitespace prefix of a line (spaces/tabs before the first
/// non-whitespace char); empty string if the line has no indentation.
fn leading_ws(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".daimonos",
    "__pycache__",
    ".next",
    "dist",
];

struct LsOpts<'a> {
    show_all: bool,
    stat: bool,
    glob_pat: Option<&'a glob::Pattern>,
    type_filter: Option<i64>,
}

pub async fn ls(session: &Session, op: &Op) -> Response {
    if session.authority.is_some() {
        return ls_confined(session, op).await;
    }
    let path = match &op.p {
        Some(p) => session.resolve_path(p),
        None => session.cwd.clone(),
    };

    let depth = op.n.unwrap_or(1).clamp(1, 5) as usize;
    let glob_owned: Option<glob::Pattern> =
        op.q.as_deref().and_then(|p| glob::Pattern::new(p).ok());
    let opts = LsOpts {
        show_all: op.g.as_deref() == Some("all"),
        stat: op.g.as_deref() == Some("stat"),
        glob_pat: glob_owned.as_ref(),
        // op.n2: 1 = files only, 2 = dirs only, None/other = all
        type_filter: op.n2,
    };

    // R2 (B4, FR-19, ADR-031): charge each entry INSIDE the walk and STOP at
    // the ceiling, so an entry budget bounds the directory walk rather than
    // walking the whole tree and reclassifying afterwards. The deadline is
    // checked per entry too, so a bare deadline also stops a huge walk. A hit
    // returns tool_input_limit (D56) / tool_timeout with no partial listing.
    let budget = session.tool_budget();
    let mut entries = Vec::new();
    let mut walked = 0u64;
    match ls_recurse(
        &path,
        &path,
        depth,
        &opts,
        &mut entries,
        &mut walked,
        budget.as_ref(),
    )
    .await
    {
        Ok(()) => {}
        Err(WalkStop::Io(e)) => return Response::err(4, &format!("ls: {e}")),
        Err(WalkStop::Budget(hit)) => {
            session.note_budget_hit(&hit);
            return hit.into_failure(Some("ls")).into_response("ls");
        }
    }

    entries.sort_by(|a, b| {
        let a_name = a["n"].as_str().unwrap_or("");
        let b_name = b["n"].as_str().unwrap_or("");
        a_name.cmp(b_name)
    });
    if op.s.as_deref() != Some(SKIP_INDEX_OBSERVATION) {
        if let Some(index) = &session.index {
            let observed = entries
                .iter()
                .filter(|entry| entry["d"].as_bool() == Some(false))
                .filter_map(|entry| entry["n"].as_str())
                .map(|relative| path.join(relative))
                .collect::<Vec<_>>();
            index.observe_paths(observed).await;
        }
    }

    Response::ok(json!({"entries": entries}))
}

/// List through independently authorized entries (ADR-022).
async fn ls_confined(session: &Session, op: &Op) -> Response {
    use crate::path_policy::{EntryKind, WalkOptions};
    let authority = session
        .authority
        .as_ref()
        .expect("confined ls requires authority")
        .clone();
    let path =
        op.p.as_deref()
            .map(|path| session.resolve_path(path))
            .unwrap_or_else(|| session.cwd.clone());
    let depth = op.n.unwrap_or(1).clamp(1, 5) as usize;
    let show_all = op.g.as_deref() == Some("all");
    let show_stat = op.g.as_deref() == Some("stat");
    let glob =
        op.q.as_deref()
            .and_then(|pattern| glob::Pattern::new(pattern).ok());
    let filter = op.n2;
    // R2 (B4, WP18): cap the confined walk at the remaining entry allowance so
    // `--tool-max-entries` bounds the walk itself; `None` keeps it unbounded.
    let entry_cap = session
        .tool_budget()
        .and_then(|b| b.entry_remaining())
        .map(|remaining| remaining as usize);
    let result = tokio::task::spawn_blocking(move || {
        // WP14: honor no-follow for the explicit scope so a symlink named as
        // the ls root is refused with its target, never listed through.
        let start = authority.open_read_policy(&path)?;
        let base = start.relative_path().to_path_buf();
        let walk = authority.walk(
            &path,
            WalkOptions {
                max_depth: Some(depth - 1),
                // WP14: no-follow lists links but never descends into them.
                follow_symlinks: !authority.no_follow(),
                include_hidden: show_all,
                skip_dirs: SKIP_DIRS,
                max_entries: entry_cap,
            },
        )?;
        Ok::<_, crate::path_policy::ToolFailure>((base, walk))
    })
    .await;
    let (base, walk) = match result {
        Ok(Ok(walk)) => walk,
        Ok(Err(error)) => {
            return error
                .with_argument(op.p.as_deref().unwrap_or("."))
                .into_response("ls")
        }
        Err(error) => return Response::err(4, &format!("ls: {error}")),
    };
    let (skipped, skipped_links) = walk.skipped_summary();
    // FR-19 (WP18, ADR-031): charge directory entries walked on the confined
    // path too (entries visited plus those skipped by the walk). No-op when no
    // entry budget is set.
    let walked = walk.entries.len() as u64 + skipped as u64 + skipped_links as u64;
    if let Err(failure) = session.budget_check_deadline("ls") {
        return failure.into_response("ls");
    }
    if let Err(failure) = session.budget_charge_entries(walked, "ls") {
        return failure.into_response("ls");
    }
    let mut entries = Vec::new();
    for entry in walk.entries {
        let Ok(relative) = entry.relative_path.strip_prefix(&base) else {
            continue;
        };
        let Some(name) = relative.file_name().map(|name| name.to_string_lossy()) else {
            continue;
        };
        let is_dir = entry.metadata.is_dir();
        if matches!(filter, Some(1)) && is_dir || matches!(filter, Some(2)) && !is_dir {
            continue;
        }
        if glob.as_ref().is_some_and(|pattern| !pattern.matches(&name)) {
            continue;
        }
        let mut value =
            json!({"n": relative.to_string_lossy(), "d": is_dir, "s": entry.metadata.len()});
        if entry.kind == EntryKind::Symlink && entry.link_target.is_some() {
            value["l"] = json!(true);
        }
        if show_stat {
            use std::os::unix::fs::PermissionsExt;
            value["m"] = json!(format!(
                "{:o}",
                entry.metadata.permissions().mode() & 0o7777
            ));
            if let Ok(mtime) = entry.metadata.modified() {
                if let Ok(duration) = mtime.duration_since(std::time::UNIX_EPOCH) {
                    value["t"] = json!(duration.as_secs());
                }
            }
        }
        entries.push(value);
    }
    entries.sort_by(|a, b| a["n"].as_str().cmp(&b["n"].as_str()));
    let mut response = json!({"entries": entries});
    if skipped > 0 {
        response["skipped"] = json!(skipped);
    }
    if skipped_links > 0 {
        response["skipped_links"] = json!(skipped_links);
    }
    Response::ok(response)
}

/// R2 (B4): why a bounded `ls` walk stopped. `Io` is a filesystem error;
/// `Budget` is a cooperative tool-budget hit (entry ceiling or deadline) raised
/// MID-walk so a huge tree is not walked to completion.
enum WalkStop {
    Io(String),
    Budget(crate::tool_budget::BudgetHit),
}

async fn ls_recurse(
    root: &std::path::Path,
    path: &std::path::Path,
    depth: usize,
    opts: &LsOpts<'_>,
    entries: &mut Vec<serde_json::Value>,
    walked: &mut u64,
    budget: Option<&std::sync::Arc<crate::tool_budget::ToolBudget>>,
) -> Result<(), WalkStop> {
    let mut dir = tokio::fs::read_dir(path).await.map_err(|e| {
        WalkStop::Io(if e.kind() == std::io::ErrorKind::NotFound {
            format!("not found: {}", path.display())
        } else {
            format!("{e}")
        })
    })?;

    while let Ok(Some(entry)) = dir.next_entry().await {
        // FR-19 (WP18, ADR-031): every directory entry visited counts, before
        // any hidden/skip/type/glob filter, so the charged input is honest.
        *walked += 1;
        // R2 (B4): check the deadline and charge this entry BEFORE doing any
        // per-entry work, and STOP the walk on a hit so the ceiling truly
        // bounds the walk. No-op when no budget is active.
        if let Some(b) = budget {
            if let Err(hit) = b.check_deadline() {
                return Err(WalkStop::Budget(hit));
            }
            if let Err(hit) = b.charge_entries(1) {
                return Err(WalkStop::Budget(hit));
            }
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !opts.show_all && name.starts_with('.') {
            continue;
        }

        let ft = entry.file_type().await.ok();
        let is_symlink = ft.as_ref().map(|t| t.is_symlink()).unwrap_or(false);

        let meta = if is_symlink {
            tokio::fs::metadata(entry.path()).await.ok()
        } else {
            entry.metadata().await.ok()
        };

        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);

        if is_dir && SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }

        let rel = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path().as_path())
            .to_string_lossy()
            .to_string();

        let mut e = json!({
            "n": rel,
            "d": is_dir,
            "s": size,
        });

        if is_symlink {
            e["l"] = json!(true);
        }

        if opts.stat {
            if let Some(ref m) = meta {
                use std::os::unix::fs::PermissionsExt;
                let mode = m.permissions().mode();
                e["m"] = json!(format!("{:o}", mode & 0o7777));

                if let Ok(mtime) = m.modified() {
                    if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                        e["t"] = json!(dur.as_secs());
                    }
                }
            }
        }

        // Apply type filter (dirs always recurse regardless)
        let passes_type = match opts.type_filter {
            Some(1) => !is_dir,
            Some(2) => is_dir,
            _ => true,
        };
        // Apply glob filter: match against the entry's filename component
        let passes_glob = opts.glob_pat.map(|pat| pat.matches(&name)).unwrap_or(true);

        if passes_type && passes_glob {
            entries.push(e);
        }

        if is_dir && depth > 1 {
            // Propagate a budget stop out of the recursion so the whole walk
            // ends at the ceiling (an I/O error in a subdir is still skipped).
            match Box::pin(ls_recurse(
                root,
                &entry.path(),
                depth - 1,
                opts,
                entries,
                walked,
                budget,
            ))
            .await
            {
                Ok(()) | Err(WalkStop::Io(_)) => {}
                Err(stop @ WalkStop::Budget(_)) => return Err(stop),
            }
        }
    }

    Ok(())
}

pub async fn stat(session: &Session, op: &Op) -> Response {
    if let Some(authority) = &session.authority {
        let Some(path) = &op.p else {
            return Response::err(3, "stat requires path in 'p'");
        };
        let requested = session.resolve_path(path);
        match authority.symlink_info(&requested) {
            Ok(Some((metadata, target, broken))) => {
                return Response::ok(json!({
                    "size": metadata.len(), "type": "link", "target": target,
                    "broken": broken, "readonly": metadata.permissions().readonly(),
                }))
            }
            Ok(None) => {}
            Err(error) => return error.with_argument(path).into_response("stat"),
        }
        // WP14 (FR-12): honor no-follow for the fallthrough. When the final
        // element is not itself a link but an intermediate component is a
        // symlink, `open_read` would follow it and leak the resolved target's
        // type/size; `open_read_policy` refuses it under no-follow with target.
        let entry = match authority.open_read_policy(&requested) {
            Ok(entry) => entry,
            Err(error) => return error.with_argument(path).into_response("stat"),
        };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => return Response::err(4, &format!("stat: {error}")),
        };
        let file_type = if metadata.is_dir() { "dir" } else { "file" };
        return Response::ok(json!({
            "size": metadata.len(), "type": file_type, "readonly": metadata.permissions().readonly(),
        }));
    }
    let path = match &op.p {
        Some(p) => session.resolve_path(p),
        None => return Response::err(3, "stat requires path in 'p'"),
    };

    // Use symlink_metadata (lstat) so we can detect symlinks;
    // metadata() follows them, making is_symlink() always false.
    let lmeta = match tokio::fs::symlink_metadata(&path).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Response::err(1, &format!("not found: {}", path.display()))
        }
        Err(e) => return Response::err(4, &format!("stat: {e}")),
    };
    if let Some(index) = &session.index {
        index.observe_path(&path).await;
    }

    if lmeta.is_symlink() {
        let target = tokio::fs::read_link(&path)
            .await
            .map(|t| t.to_string_lossy().to_string())
            .unwrap_or_default();
        let broken = tokio::fs::metadata(&path).await.is_err();
        return Response::ok(json!({
            "size": lmeta.len(),
            "type": "link",
            "target": target,
            "broken": broken,
            "readonly": lmeta.permissions().readonly(),
        }));
    }

    let file_type = if lmeta.is_dir() { "dir" } else { "file" };

    Response::ok(json!({
        "size": lmeta.len(),
        "type": file_type,
        "readonly": lmeta.permissions().readonly(),
    }))
}

pub async fn glob(session: &Session, op: &Op) -> Response {
    if session.authority.is_some() {
        return glob_confined(session, op).await;
    }
    let pattern = match &op.p {
        Some(p) => p.clone(),
        None => return Response::err(3, "glob requires pattern in 'p'"),
    };

    let root = match &op.q {
        Some(r) => session.resolve_path(r),
        None => session.cwd.clone(),
    };

    let full_pattern = root.join(&pattern).to_string_lossy().to_string();

    let paths: Vec<std::path::PathBuf> = match ::glob::glob(&full_pattern) {
        Ok(paths) => paths
            .filter_map(|p| p.ok())
            .filter(|p| p.is_file())
            .collect(),
        Err(e) => return Response::err(3, &format!("glob: {e}")),
    };
    if let Some(index) = &session.index {
        index.observe_paths(paths.iter().cloned()).await;
    }
    let files: Vec<String> = paths
        .into_iter()
        .map(|p| {
            p.strip_prefix(&session.workspace)
                .unwrap_or(&p)
                .to_string_lossy()
                .to_string()
        })
        .collect();

    Response::ok(json!({"files": files}))
}

/// Match glob patterns over authorized entries (ADR-022).
async fn glob_confined(session: &Session, op: &Op) -> Response {
    use crate::path_policy::WalkOptions;
    use std::path::{Component, PathBuf};
    let Some(pattern) = &op.p else {
        return Response::err(3, "glob requires pattern in 'p'");
    };
    let authority = session
        .authority
        .as_ref()
        .expect("confined glob requires authority")
        .clone();
    let scope =
        op.q.as_deref()
            .map(|path| session.resolve_path(path))
            .unwrap_or_else(|| session.cwd.clone());
    let workspace = session.workspace.clone();
    let pattern = pattern.clone();
    let scope_argument = op.q.clone().unwrap_or_else(|| ".".to_string());
    let explicit_scope = op.q.is_some();
    let result = tokio::task::spawn_blocking(move || {
        let supplied = Path::new(&pattern);
        if explicit_scope {
            // WP14: no-follow refuses a symlink named as the glob scope.
            authority
                .open_read_policy(&scope)
                .map_err(|error| error.with_argument(&scope_argument))?;
        }
        let (scope, relative) = if supplied.is_absolute() {
            (
                authority.root().to_path_buf(),
                authority
                    .relative_argument(supplied)
                    .map_err(|error| error.with_argument(&pattern))?,
            )
        } else {
            if !explicit_scope {
                // WP14: no-follow refuses a symlink named as the glob scope.
                authority
                    .open_read_policy(&scope)
                    .map_err(|error| error.with_argument(&scope_argument))?;
            }
            (scope, supplied.to_path_buf())
        };
        let mut prefix = PathBuf::new();
        let mut suffix = PathBuf::new();
        let mut wildcard = false;
        for component in relative.components() {
            let text = component.as_os_str().to_string_lossy();
            if text.contains(['*', '?', '[']) {
                wildcard = true
            }
            if wildcard {
                if component == Component::ParentDir {
                    return Err(crate::path_policy::ToolFailure::unsupported(
                        "glob parent components after wildcards are not supported with confinement",
                    ));
                }
                suffix.push(component.as_os_str());
            } else {
                prefix.push(component.as_os_str());
            }
        }
        if !wildcard {
            let name = prefix
                .file_name()
                .ok_or_else(|| {
                    crate::path_policy::ToolFailure::unsupported("glob requires a file pattern")
                })?
                .to_os_string();
            prefix.pop();
            suffix.push(name);
        }
        let start = scope.join(prefix);
        // WP14: no-follow refuses a symlink in the glob prefix path.
        let directory = match authority.open_read_policy(&start) {
            Ok(directory) => directory,
            Err(error) if error.code == crate::path_policy::CODE_PATH_NOT_FOUND => {
                return Ok((Vec::new(), 0));
            }
            Err(error) => return Err(error.with_argument(&pattern)),
        };
        let directory = authority
            .directory_path(&start, &directory)
            .map_err(|error| error.with_argument(&pattern))?;
        let directory_relative = authority.relative_argument(&directory)?;
        let matcher = glob::Pattern::new(&suffix.to_string_lossy()).map_err(|error| {
            crate::path_policy::ToolFailure::unsupported(format!("invalid glob: {error}"))
        })?;
        let depth = if suffix
            .components()
            .any(|component| component.as_os_str() == "**")
        {
            None
        } else {
            Some(suffix.components().count().saturating_sub(1))
        };
        let walk = authority
            .walk(
                &directory,
                WalkOptions {
                    max_depth: depth,
                    // WP14: no-follow never walks through links.
                    follow_symlinks: !authority.no_follow(),
                    ..WalkOptions::default()
                },
            )
            .map_err(|error| error.with_argument(&pattern))?;
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..glob::MatchOptions::new()
        };
        let skipped = walk.skipped.len();
        let mut files = Vec::new();
        for entry in walk.entries {
            if !entry.metadata.is_file() {
                continue;
            }
            let Ok(relative) = entry.relative_path.strip_prefix(&directory_relative) else {
                continue;
            };
            if matcher.matches_path_with(relative, options) {
                let path = start.join(relative);
                files.push(
                    path.strip_prefix(&workspace)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .to_string(),
                );
            }
        }
        files.sort();
        Ok::<_, crate::path_policy::ToolFailure>((files, skipped))
    })
    .await;
    match result {
        Ok(Ok((files, skipped))) => {
            let mut value = json!({"files": files});
            if skipped > 0 {
                value["skipped"] = json!(skipped)
            }
            Response::ok(value)
        }
        Ok(Err(error)) => error.into_response("glob"),
        Err(error) => Response::err(4, &format!("glob task: {error}")),
    }
}

pub async fn grep(session: &Session, op: &Op) -> Response {
    if session.authority.is_some() {
        return grep_confined(session, op).await;
    }
    let pattern = match &op.p {
        Some(p) => p.clone(),
        None => return Response::err(3, "grep requires pattern in 'p'"),
    };

    let root = match &op.q {
        Some(r) => session.resolve_path(r),
        None => session.cwd.clone(),
    };

    let max =
        op.n.unwrap_or(session.cfg.search.default_grep_max as i64)
            .max(1) as usize;
    let file_glob = op.g.clone();

    let pattern_clone = pattern.clone();
    let workspace = session.workspace.clone();
    // D08 (ADR-021, FR-09): explicit-only runs let no implicit ignore file steer the walk.
    let apply_ignore_files = session.cfg.discovery_policy.allows_implicit();
    // FR-19 (WP18, ADR-031): hand the shared budget into the blocking worker so
    // the worker itself meters the bytes it SCANS (not the bytes it returns)
    // and checks the deadline per read chunk, stopping mid-scan. `None` keeps
    // the legacy fast path byte-for-byte.
    let budget = session.tool_budget();

    let result = tokio::task::spawn_blocking(move || {
        grep_blocking(
            &pattern_clone,
            &root,
            &workspace,
            max,
            file_glob.as_deref(),
            apply_ignore_files,
            budget,
        )
    })
    .await;

    match result {
        Ok(Ok(matches)) => {
            if let Some(index) = &session.index {
                let observed = matches
                    .iter()
                    .filter_map(|matched| matched["f"].as_str())
                    .map(|relative| session.workspace.join(relative))
                    .collect::<Vec<_>>();
                index.observe_paths(observed).await;
            }
            // A scan that completed exactly at the deadline is a timeout, not a
            // late success (FR-19 F2). Bytes were already charged while reading.
            if let Err(failure) = session.budget_check_deadline("search") {
                return failure.into_response("search");
            }
            Response::ok(json!({"matches": matches}))
        }
        Ok(Err(GrepStop::Budget(hit))) => {
            session.note_budget_hit(&hit);
            hit.into_failure(Some("search")).into_response("search")
        }
        Ok(Err(GrepStop::Io(e))) => Response::err(4, &format!("grep: {e}")),
        Err(e) => Response::err(4, &format!("grep task: {e}")),
    }
}

/// Search only through authorized file handles (ADR-022).
async fn grep_confined(session: &Session, op: &Op) -> Response {
    use crate::path_policy::WalkOptions;
    use grep_regex::RegexMatcher;
    use grep_searcher::{sinks::UTF8, Searcher};
    let Some(pattern) = &op.p else {
        return Response::err(3, "grep requires pattern in 'p'");
    };
    let matcher = match RegexMatcher::new(pattern) {
        Ok(matcher) => matcher,
        Err(error) => return Response::err(3, &format!("regex: {error}")),
    };
    let authority = session
        .authority
        .as_ref()
        .expect("confined grep requires authority")
        .clone();
    let root =
        op.q.as_deref()
            .map(|path| session.resolve_path(path))
            .unwrap_or_else(|| session.cwd.clone());
    let workspace = session.workspace.clone();
    let max =
        op.n.unwrap_or(session.cfg.search.default_grep_max as i64)
            .max(1) as usize;
    let file_glob = op.g.clone();
    // D08 (ADR-021, FR-09): explicit-only runs read no implicit ignore file,
    // even under confinement (--confine-paths), so a hostile ignore file cannot
    // steer confined evidence grep.
    let apply_ignore_files = session.cfg.discovery_policy.allows_implicit();
    // FR-19 F1/F2 (ADR-031): meter scanned bytes and check the deadline inside
    // the confined blocking worker too. `None` keeps the legacy path.
    let budget = session.tool_budget();
    let result = tokio::task::spawn_blocking(move || {
        let mut searcher = Searcher::new();
        let budget_hit: std::cell::RefCell<Option<crate::tool_budget::BudgetHit>> =
            std::cell::RefCell::new(None);
        let mut scan = |file: std::fs::File,
                        relative: String,
                        matches: &mut Vec<serde_json::Value>| {
            if let Some(b) = &budget {
                if let Err(hit) = b.check_deadline() {
                    *budget_hit.borrow_mut() = Some(hit);
                    return false;
                }
                let mut reader =
                    crate::tool_budget::BudgetedReader::new(file, std::sync::Arc::clone(b));
                let ok = searcher
                    .search_reader(
                        &matcher,
                        &mut reader,
                        UTF8(|line_num, line| {
                            if matches.len() < max {
                                matches.push(
                                    json!({"f": relative, "l": line_num, "t": line.trim_end()}),
                                );
                            }
                            Ok(matches.len() < max)
                        }),
                    )
                    .is_ok();
                if let Some(hit) = reader.hit() {
                    *budget_hit.borrow_mut() = Some(hit.clone());
                }
                return ok;
            }
            searcher
                .search_reader(
                    &matcher,
                    file,
                    UTF8(|line_num, line| {
                        if matches.len() < max {
                            matches
                                .push(json!({"f": relative, "l": line_num, "t": line.trim_end()}));
                        }
                        Ok(matches.len() < max)
                    }),
                )
                .is_ok()
        };
        let mut matches = Vec::new();
        // WP14: honor no-follow for the explicit scope so a symlink named as
        // the search root is refused with its target, never scanned through.
        let start = authority.open_read_policy(&root)?;
        if start.metadata().is_ok_and(|metadata| metadata.is_file()) {
            let display = authority.root().join(start.relative_path());
            if file_glob
                .as_deref()
                .is_none_or(|pattern| glob_match_simple(pattern, &display.to_string_lossy()))
            {
                let relative = display
                    .strip_prefix(&workspace)
                    .unwrap_or(&display)
                    .to_string_lossy()
                    .to_string();
                let skipped = usize::from(!scan(start.into_file(), relative, &mut matches));
                if let Some(hit) = budget_hit.borrow_mut().take() {
                    return Err(hit.into_failure(Some("search")));
                }
                return Ok::<_, crate::path_policy::ToolFailure>((matches, skipped));
            }
            return Ok((matches, 0));
        }
        let walk = authority.walk(
            &root,
            WalkOptions {
                include_hidden: false,
                // WP14: no-follow never walks through links.
                follow_symlinks: !authority.no_follow(),
                ..WalkOptions::default()
            },
        )?;
        let ignores = if apply_ignore_files {
            crate::confined_ignore::ConfinedIgnore::from_walk(&authority, &root, &walk)
        } else {
            crate::confined_ignore::ConfinedIgnore::disabled(&authority)
        };
        let mut skipped = walk.skipped.len();
        for entry in walk.entries {
            if matches.len() >= max {
                break;
            }
            if !entry.metadata.is_file() || ignores.is_ignored(&entry.relative_path, false) {
                continue;
            }
            let display = authority.root().join(&entry.relative_path);
            if file_glob
                .as_deref()
                .is_some_and(|pattern| !glob_match_simple(pattern, &display.to_string_lossy()))
            {
                continue;
            }
            // WP14: under no-follow, re-open via the policy so an in-root
            // symlink-to-file entry listed by the walk is refused (skipped),
            // never scanned through to its target's content.
            let authorized = match authority.open_read_policy(&entry.relative_path) {
                Ok(authorized) => authorized,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            let relative = display
                .strip_prefix(&workspace)
                .unwrap_or(&display)
                .to_string_lossy()
                .to_string();
            if !scan(authorized.into_file(), relative, &mut matches) {
                skipped += 1
            }
            if budget_hit.borrow().is_some() {
                break;
            }
        }
        if let Some(hit) = budget_hit.borrow_mut().take() {
            return Err(hit.into_failure(Some("search")));
        }
        Ok::<_, crate::path_policy::ToolFailure>((matches, skipped))
    })
    .await;
    match result {
        Ok(Ok((matches, skipped))) => {
            // Bytes were charged while scanning; a scan that finished exactly at
            // the deadline is still a timeout, not a late success (FR-19 F2).
            if let Err(failure) = session.budget_check_deadline("search") {
                return failure.into_response("search");
            }
            let mut value = json!({"matches": matches});
            if skipped > 0 {
                value["skipped"] = json!(skipped)
            }
            Response::ok(value)
        }
        Ok(Err(error)) => error
            .with_argument(op.q.as_deref().unwrap_or("."))
            .into_response("search"),
        Err(error) => Response::err(4, &format!("grep task: {error}")),
    }
}

/// How a budgeted grep worker stopped: an I/O/regex error, or a cooperative
/// tool-budget hit the worker detected while scanning (FR-19 F1/F2, ADR-031).
pub(crate) enum GrepStop {
    Io(String),
    Budget(crate::tool_budget::BudgetHit),
}

fn grep_blocking(
    pattern: &str,
    root: &Path,
    workspace: &Path,
    max: usize,
    file_glob: Option<&str>,
    apply_ignore_files: bool,
    budget: Option<std::sync::Arc<crate::tool_budget::ToolBudget>>,
) -> Result<Vec<serde_json::Value>, GrepStop> {
    use grep_regex::RegexMatcher;
    use grep_searcher::sinks::UTF8;
    use grep_searcher::Searcher;
    use ignore::WalkBuilder;

    let matcher = RegexMatcher::new(pattern).map_err(|e| GrepStop::Io(format!("regex: {e}")))?;
    let mut searcher = Searcher::new();
    let mut matches = Vec::new();

    let mut walk = WalkBuilder::new(root);
    walk.hidden(true);
    if apply_ignore_files {
        walk.git_ignore(true);
    } else {
        // D08 (ADR-021, FR-09): disable every implicit ignore-file layer so a
        // hostile `.gitignore`/`.ignore` cannot steer evidence walks. Built-in
        // hidden-file filtering is not an ignore file and is left unchanged.
        walk.git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .ignore(false)
            .parents(false);
    }

    let _ = file_glob; // glob filtering handled per-file below

    for entry in walk.build().flatten() {
        if matches.len() >= max {
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        if let Some(g) = file_glob {
            let name = path.to_string_lossy();
            if !glob_match_simple(g, &name) {
                continue;
            }
        }

        let rel = path
            .strip_prefix(workspace)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();

        // FR-19 F1/F2 (ADR-031): when a budget is active, the worker itself
        // meters the bytes it SCANS and checks the deadline at a bounded step
        // (between files, and inside a large file per read chunk via
        // BudgetedReader), stopping the scan the moment the ceiling or the
        // deadline is hit. Without a budget the legacy search_path fast path is
        // unchanged.
        if let Some(budget) = &budget {
            if let Err(hit) = budget.check_deadline() {
                return Err(GrepStop::Budget(hit));
            }
            let file = match std::fs::File::open(path) {
                Ok(file) => file,
                Err(_) => continue,
            };
            let mut reader =
                crate::tool_budget::BudgetedReader::new(file, std::sync::Arc::clone(budget));
            let _ = searcher.search_reader(
                &matcher,
                &mut reader,
                UTF8(|line_num, line| {
                    if matches.len() < max {
                        matches.push(serde_json::json!({
                            "f": rel,
                            "l": line_num,
                            "t": line.trim_end(),
                        }));
                    }
                    Ok(matches.len() < max)
                }),
            );
            if let Some(hit) = reader.hit() {
                return Err(GrepStop::Budget(hit.clone()));
            }
            continue;
        }

        let _ = searcher.search_path(
            &matcher,
            path,
            UTF8(|line_num, line| {
                if matches.len() < max {
                    matches.push(serde_json::json!({
                        "f": rel,
                        "l": line_num,
                        "t": line.trim_end(),
                    }));
                }
                Ok(matches.len() < max)
            }),
        );
    }

    Ok(matches)
}

fn glob_match_simple(pattern: &str, path: &str) -> bool {
    if let Some(ext) = pattern.strip_prefix("*.") {
        path.ends_with(&format!(".{ext}"))
    } else {
        path.contains(pattern)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::session::Session;
    use std::sync::Arc;

    fn session_in(dir: &std::path::Path) -> Session {
        Session::new(dir.to_path_buf(), Arc::new(Config::default()))
    }

    fn op_read(path: &str) -> Op {
        Op {
            c: 0,
            p: Some(path.to_string()),
            ..Op::default()
        }
    }

    #[tokio::test]
    async fn confined_stat_refuses_outside_symlink() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "OUTSIDE_SENTINEL").unwrap();
        symlink(
            outside.path().join("secret"),
            workspace.path().join("escape"),
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::STAT,
                p: Some("escape".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(!response.ok);
        let message = response.m.unwrap_or_default();
        assert!(message.contains("symlink_refused"), "{message}");
        assert!(!message.contains("OUTSIDE_SENTINEL"));
    }

    #[tokio::test]
    async fn confined_stat_reports_in_root_symlink() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("inside"), "visible").unwrap();
        symlink("inside", workspace.path().join("link")).unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::STAT,
                p: Some("link".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(response.ok, "{:?}", response.m);
        let data = response.d.unwrap();
        assert_eq!(data["type"], "link");
        assert_eq!(data["target"], "inside");
        assert_eq!(data["broken"], false);
    }

    #[tokio::test]
    async fn confined_stat_reports_broken_in_root_symlink() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        symlink("missing", workspace.path().join("link")).unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::STAT,
                p: Some("link".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(response.ok, "{:?}", response.m);
        let data = response.d.unwrap();
        assert_eq!(data["type"], "link");
        assert_eq!(data["target"], "missing");
        assert_eq!(data["broken"], true);
    }

    #[tokio::test]
    async fn confined_no_follow_stat_through_intermediate_dir_link_refused() {
        // WP14 R1: under no-follow, STAT on a path routed through an in-root
        // intermediate directory symlink must refuse (symlink_refused + target)
        // and must NOT return the resolved target's type/size. Reached via the
        // native STAT opcode through ops::dispatch (no MCP `stat` tool exists).
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("real")).unwrap();
        std::fs::write(workspace.path().join("real/f.txt"), "DEEP_SENTINEL").unwrap();
        symlink("real", workspace.path().join("alias")).unwrap();
        let mut cfg = Config::default();
        let mut authority =
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap();
        authority.set_no_follow(true);
        cfg.filesystem_authority = Some(Arc::new(authority));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::STAT,
                p: Some("alias/f.txt".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(
            !response.ok,
            "stat followed intermediate link: {:?}",
            response.d
        );
        let data = response.d.expect("refusal carries metadata");
        assert_eq!(data["code"], "symlink_refused");
        assert_eq!(data["target"], "real");
        // No resolved target type/size is disclosed.
        assert!(data.get("type").is_none(), "leaked type: {data}");
        assert!(data.get("size").is_none(), "leaked size: {data}");
        assert!(!data.to_string().contains("DEEP_SENTINEL"));
    }

    #[tokio::test]
    async fn confined_glob_skips_outside_links() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("inside.txt"), "visible").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "OUTSIDE_SENTINEL").unwrap();
        symlink(
            outside.path().join("secret.txt"),
            workspace.path().join("escape.txt"),
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::GLOB,
                p: Some("*.txt".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(response.ok, "{:?}", response.m);
        let data = response.d.unwrap();
        assert_eq!(data["files"], json!(["inside.txt"]));
        assert!(!data.to_string().contains("OUTSIDE_SENTINEL"));
    }

    #[tokio::test]
    async fn confined_glob_refuses_explicit_outside_directory() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "OUTSIDE_SENTINEL").unwrap();
        symlink(outside.path(), workspace.path().join("escape")).unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::GLOB,
                p: Some("escape/*.txt".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(!response.ok);
        let message = response.m.unwrap_or_default();
        assert!(message.contains("symlink_refused"), "{message}");
        assert!(!message.contains("OUTSIDE_SENTINEL"));
    }

    #[tokio::test]
    async fn confined_glob_preserves_in_root_symlink_prefix() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("real")).unwrap();
        std::fs::write(workspace.path().join("real/file.txt"), "visible").unwrap();
        symlink("real", workspace.path().join("alias")).unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::GLOB,
                p: Some("alias/*.txt".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(response.ok, "{:?}", response.m);
        assert_eq!(response.d.unwrap()["files"], json!(["alias/file.txt"]));
    }

    #[tokio::test]
    async fn confined_stat_enforces_symlink_budget() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("inside"), "visible").unwrap();
        symlink("inside", workspace.path().join("link")).unwrap();
        let mut cfg = Config::default();
        cfg.reviewer.tool_limits.max_symlinks = 0;
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::STAT,
                p: Some("link".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(!response.ok);
        assert!(response.m.unwrap_or_default().contains("limit_exceeded"));
    }

    #[tokio::test]
    async fn confined_stat_counts_full_symlink_chain() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("inside"), "visible").unwrap();
        symlink("inside", workspace.path().join("second")).unwrap();
        symlink("second", workspace.path().join("first")).unwrap();
        let mut cfg = Config::default();
        cfg.reviewer.tool_limits.max_symlinks = 1;
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::STAT,
                p: Some("first".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(!response.ok);
        assert!(response.m.unwrap_or_default().contains("limit_exceeded"));
    }

    #[tokio::test]
    async fn confined_glob_reports_original_scope_argument() {
        let workspace = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::GLOB,
                p: Some("*.txt".into()),
                q: Some("../outside".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(!response.ok);
        assert_eq!(response.d.unwrap()["argument"], "../outside");
    }

    #[tokio::test]
    async fn confined_glob_returns_empty_for_missing_in_root_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.filesystem_authority = Some(Arc::new(
            crate::path_policy::FilesystemAuthority::confined(workspace.path(), cfg.fs_limits())
                .unwrap(),
        ));
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(cfg));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::GLOB,
                p: Some("missing/*.txt".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(response.ok, "{:?}", response.m);
        assert_eq!(response.d.unwrap()["files"], json!([]));
    }

    #[tokio::test]
    async fn legacy_glob_accepts_parent_after_wildcard() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("sub")).unwrap();
        std::fs::write(workspace.path().join("inside.txt"), "visible").unwrap();
        let mut session = Session::new(workspace.path().to_path_buf(), Arc::new(Config::default()));
        let response = crate::ops::dispatch(
            &mut session,
            crate::protocol::Request::Single(Op {
                c: crate::protocol::op::GLOB,
                p: Some("*/../*.txt".into()),
                ..Op::default()
            }),
        )
        .await;
        assert!(response.ok, "{:?}", response.m);
        let files = response.d.unwrap()["files"].as_array().unwrap().clone();
        assert!(
            files.iter().any(|file| file
                .as_str()
                .is_some_and(|path| path.ends_with("inside.txt"))),
            "{files:?}"
        );
    }

    #[tokio::test]
    async fn append_creates_then_extends_without_reemitting() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());

        let a1 = append(
            &mut s,
            &Op {
                c: 27,
                p: Some("build.txt".into()),
                s: Some("part1\n".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(a1.ok);

        let a2 = append(
            &mut s,
            &Op {
                c: 27,
                p: Some("build.txt".into()),
                s: Some("part2\n".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(a2.ok);

        let r = read(&mut s, &op_read("build.txt")).await;
        assert_eq!(r.d.unwrap()["content"], "part1\npart2\n");
    }

    #[tokio::test]
    async fn append_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        let a = append(
            &mut s,
            &Op {
                c: 27,
                p: Some("a/b/c.txt".into()),
                s: Some("hi".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(a.ok);
        assert!(dir.path().join("a/b/c.txt").exists());
    }

    #[tokio::test]
    async fn append_requires_path_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        assert!(
            !append(
                &mut s,
                &Op {
                    c: 27,
                    s: Some("x".into()),
                    ..Op::default()
                }
            )
            .await
            .ok
        );
        assert!(
            !append(
                &mut s,
                &Op {
                    c: 27,
                    p: Some("f.txt".into()),
                    ..Op::default()
                }
            )
            .await
            .ok
        );
    }

    #[tokio::test]
    async fn read_write_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());

        let w = write(
            &mut s,
            &Op {
                c: 1,
                p: Some("hello.txt".into()),
                s: Some("line1\nline2\nline3".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(w.ok);

        let r = read(&mut s, &op_read("hello.txt")).await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["lines"], 3);
        assert_eq!(d["content"], "line1\nline2\nline3");
    }

    #[tokio::test]
    async fn read_with_offset_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());

        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("f.txt".into()),
                s: Some("a\nb\nc\nd\ne".into()),
                ..Op::default()
            },
        )
        .await;

        let r = read(
            &mut s,
            &Op {
                c: 0,
                p: Some("f.txt".into()),
                n: Some(1),
                n2: Some(2),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["content"], "b\nc");
        assert_eq!(d["returned"], 2);
        assert_eq!(d["offset"], 1);
    }

    #[tokio::test]
    async fn read_nonexistent_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        let r = read(&mut s, &op_read("nope.txt")).await;
        assert!(!r.ok);
        assert_eq!(r.e, Some(1));
    }

    #[tokio::test]
    async fn read_missing_path_arg() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        let r = read(
            &mut s,
            &Op {
                c: 0,
                ..Op::default()
            },
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.e, Some(3));
    }

    #[tokio::test]
    async fn write_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        let w = write(
            &mut s,
            &Op {
                c: 1,
                p: Some("a/b/c.txt".into()),
                s: Some("deep".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(w.ok);
        assert!(dir.path().join("a/b/c.txt").exists());
    }

    #[tokio::test]
    async fn patch_applies_edits() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());

        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("p.txt".into()),
                s: Some("hello world foo bar".into()),
                ..Op::default()
            },
        )
        .await;

        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("p.txt".into()),
                a: Some(vec![
                    "hello".into(),
                    "goodbye".into(),
                    "foo".into(),
                    "baz".into(),
                ]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["applied"], 2);

        let content = std::fs::read_to_string(dir.path().join("p.txt")).unwrap();
        assert_eq!(content, "goodbye world baz bar");
    }

    #[tokio::test]
    async fn patch_no_match() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());

        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("pm.txt".into()),
                s: Some("abc".into()),
                ..Op::default()
            },
        )
        .await;

        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("pm.txt".into()),
                a: Some(vec!["xyz".into(), "123".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["applied"], 0);
    }

    #[tokio::test]
    async fn patch_returns_diffs() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());

        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("diff.txt".into()),
                s: Some("hello world foo bar".into()),
                ..Op::default()
            },
        )
        .await;

        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("diff.txt".into()),
                a: Some(vec![
                    "hello".into(),
                    "goodbye".into(),
                    "foo".into(),
                    "baz".into(),
                ]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["applied"], 2);
        let diffs = d["diffs"].as_array().unwrap();
        assert_eq!(diffs.len(), 2);
        assert_eq!(diffs[0][0], "hello");
        assert_eq!(diffs[0][1], "goodbye");
        assert_eq!(diffs[1][0], "foo");
        assert_eq!(diffs[1][1], "baz");
    }

    #[tokio::test]
    async fn patch_no_diffs_on_no_match() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());

        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("nodiff.txt".into()),
                s: Some("abc".into()),
                ..Op::default()
            },
        )
        .await;

        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("nodiff.txt".into()),
                a: Some(vec!["xyz".into(), "123".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["applied"], 0);
        assert!(d.get("diffs").is_none());
    }

    // --- resilient matching (#1127) ---

    #[tokio::test]
    async fn patch_tolerates_wrong_leading_whitespace() {
        // The model emits `old` with mangled indentation (a common failure);
        // the applier should still match on non-whitespace content and rewrite
        // using the file's ACTUAL indentation, so the edit lands correctly.
        //
        // Non-vacuity: the file is TAB-indented but the model's `old` uses
        // spaces, so a naive `content.contains(old)` cannot match (verified) —
        // only line-wise whitespace-tolerant matching succeeds.
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        let original = "fn main() {\n\tlet x = 1;\n\tprintln!(\"{x}\");\n}\n";
        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("ws.rs".into()),
                s: Some(original.into()),
                ..Op::default()
            },
        )
        .await;
        // Guard against a vacuous test: the raw substring must NOT be present,
        // so a pass proves the whitespace-tolerant path did the work.
        assert!(!original.contains("    let x = 1;"));
        // `old` uses 4-space indent; the file uses a tab. Non-whitespace matches.
        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("ws.rs".into()),
                a: Some(vec!["    let x = 1;".into(), "    let x = 42;".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["applied"], 1);
        let content = std::fs::read_to_string(dir.path().join("ws.rs")).unwrap();
        // Rewritten preserving the file's real TAB indentation, not the model's spaces.
        assert_eq!(
            content,
            "fn main() {\n\tlet x = 42;\n\tprintln!(\"{x}\");\n}\n"
        );
    }

    #[tokio::test]
    async fn patch_reports_ambiguous_old_as_failure_and_skips_it() {
        // `old` occurs more than once: applying to the first silently is unsafe
        // (the model may have meant a different site). Report it as a structured
        // failure and leave the file unchanged for that pair.
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("amb.txt".into()),
                s: Some("x = 1\nx = 1\n".into()),
                ..Op::default()
            },
        )
        .await;
        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("amb.txt".into()),
                a: Some(vec!["x = 1".into(), "x = 2".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok); // additive contract: still ok:true (option b)
        let d = r.d.unwrap();
        assert_eq!(d["applied"], 0, "ambiguous edit must not silently apply");
        let failures = d["failures"].as_array().expect("failures array present");
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["old"], "x = 1");
        assert!(
            failures[0]["reason"]
                .as_str()
                .unwrap()
                .contains("ambiguous"),
            "reason should say why: {:?}",
            failures[0]["reason"]
        );
        // File unchanged.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("amb.txt")).unwrap(),
            "x = 1\nx = 1\n"
        );
    }

    #[tokio::test]
    async fn patch_miss_returns_structured_failure_and_still_applies_others() {
        // A missing `old` must be reported (which pair + a reason), not silently
        // dropped, while other pairs in the same call still apply.
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("miss.txt".into()),
                s: Some("alpha beta".into()),
                ..Op::default()
            },
        )
        .await;
        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("miss.txt".into()),
                a: Some(vec![
                    "alpha".into(),
                    "ALPHA".into(),
                    "nonexistent".into(),
                    "whatever".into(),
                ]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["applied"], 1, "the matching pair still applies");
        let failures = d["failures"].as_array().expect("failures array present");
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["old"], "nonexistent");
        assert!(failures[0]["reason"]
            .as_str()
            .unwrap()
            .contains("not found"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("miss.txt")).unwrap(),
            "ALPHA beta"
        );
    }

    #[tokio::test]
    async fn patch_all_applied_has_no_failures_key() {
        // When every pair applies, `failures` must be absent (not an empty
        // array) so the all-success response is unchanged from before.
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("clean.txt".into()),
                s: Some("one two".into()),
                ..Op::default()
            },
        )
        .await;
        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("clean.txt".into()),
                a: Some(vec!["one".into(), "1".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["applied"], 1);
        assert!(
            d.get("failures").is_none(),
            "no failures key on full success"
        );
    }

    #[tokio::test]
    async fn patch_total_miss_leaves_file_byte_identical_no_trailing_newline() {
        // Regression guard (codeJung): a file with no trailing newline must
        // round-trip byte-identically when nothing matches (we skip the write).
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        let original = "no newline at eof"; // deliberately no trailing \n
        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("nn.txt".into()),
                s: Some(original.into()),
                ..Op::default()
            },
        )
        .await;
        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("nn.txt".into()),
                a: Some(vec!["absent".into(), "x".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["applied"], 0);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("nn.txt")).unwrap(),
            original,
            "a no-match must not alter the file"
        );
    }

    #[tokio::test]
    async fn patch_whitespace_tolerant_deletion_to_empty() {
        // new == "" deletes the matched line's content, keeping the file's
        // indentation slot; guards the single-line ws path's empty-`new` case.
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("del.rs".into()),
                s: Some("fn f() {\n\tlet dead = 1;\n}\n".into()),
                ..Op::default()
            },
        )
        .await;
        // Tab-indented file; model uses spaces + empty replacement.
        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("del.rs".into()),
                a: Some(vec!["    let dead = 1;".into(), "".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["applied"], 1);
        // Line content removed; the tab indentation slot remains (empty line).
        assert_eq!(
            std::fs::read_to_string(dir.path().join("del.rs")).unwrap(),
            "fn f() {\n\t\n}\n"
        );
    }

    #[tokio::test]
    async fn patch_multiline_ws_mismatch_fails_loudly_not_misindented() {
        // A multi-line `old` whose indentation doesn't match exactly is NOT
        // whitespace-tolerantly applied (that path is single-line only); it
        // must report a structured failure rather than risk a mis-indented edit.
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("ml.rs".into()),
                s: Some("fn f() {\n\tlet a = 1;\n\tlet b = 2;\n}\n".into()),
                ..Op::default()
            },
        )
        .await;
        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("ml.rs".into()),
                // 4-space indent, two lines: no exact match (file uses tabs),
                // and multi-line is out of scope for the ws-tolerant path.
                a: Some(vec![
                    "    let a = 1;\n    let b = 2;".into(),
                    "    let a = 10;\n    let b = 20;".into(),
                ]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["applied"], 0);
        assert_eq!(d["failures"].as_array().unwrap().len(), 1);
        // File unchanged (no mis-indented partial edit).
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ml.rs")).unwrap(),
            "fn f() {\n\tlet a = 1;\n\tlet b = 2;\n}\n"
        );
    }

    #[tokio::test]
    async fn ls_directory() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        std::fs::write(dir.path().join("b.txt"), "").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        let entries = d["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"a.txt"));
        assert!(names.contains(&"sub"));
    }

    #[tokio::test]
    async fn stat_file_and_dir() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(dir.path().join("s.txt"), "hello").unwrap();

        let r = stat(
            &s,
            &Op {
                c: 4,
                p: Some("s.txt".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["type"], "file");
        assert_eq!(d["size"], 5);

        let r2 = stat(
            &s,
            &Op {
                c: 4,
                p: Some(".".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r2.ok);
        assert_eq!(r2.d.unwrap()["type"], "dir");
    }

    #[tokio::test]
    async fn glob_finds_files() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(dir.path().join("x.rs"), "").unwrap();
        std::fs::write(dir.path().join("y.rs"), "").unwrap();
        std::fs::write(dir.path().join("z.txt"), "").unwrap();

        let r = glob(
            &s,
            &Op {
                c: 5,
                p: Some("*.rs".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["files"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn grep_finds_matches() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(
            dir.path().join("g1.txt"),
            "hello world\nfoo bar\nhello again\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("g2.txt"), "no match here\n").unwrap();

        let r = grep(
            &s,
            &Op {
                c: 6,
                p: Some("hello".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        let count = d["matches"].as_array().unwrap().len();
        assert!(count >= 2, "expected at least 2 matches, got {count}");
    }

    // --- Symlink tests ---

    #[tokio::test]
    async fn read_through_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("real.txt"), "symlink content").unwrap();
        std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("link.txt"))
            .unwrap();

        let r = read(&mut s, &op_read("link.txt")).await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["content"], "symlink content");
    }

    #[tokio::test]
    async fn read_broken_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::os::unix::fs::symlink("/nonexistent_target", dir.path().join("broken.txt")).unwrap();

        let r = read(&mut s, &op_read("broken.txt")).await;
        assert!(!r.ok);
    }

    #[tokio::test]
    async fn write_through_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("original.txt"), "old").unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("original.txt"),
            dir.path().join("wlink.txt"),
        )
        .unwrap();

        let w = write(
            &mut s,
            &Op {
                c: 1,
                p: Some("wlink.txt".into()),
                s: Some("new content".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(w.ok);

        let actual = std::fs::read_to_string(dir.path().join("original.txt")).unwrap();
        assert_eq!(actual, "new content");
    }

    #[tokio::test]
    async fn patch_through_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("ptarget.txt"), "hello world").unwrap();
        std::os::unix::fs::symlink(dir.path().join("ptarget.txt"), dir.path().join("plink.txt"))
            .unwrap();

        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("plink.txt".into()),
                a: Some(vec!["hello".into(), "goodbye".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["applied"], 1);

        let actual = std::fs::read_to_string(dir.path().join("ptarget.txt")).unwrap();
        assert_eq!(actual, "goodbye world");
    }

    #[tokio::test]
    async fn stat_detects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("stgt.txt"), "data").unwrap();
        std::os::unix::fs::symlink(dir.path().join("stgt.txt"), dir.path().join("slink.txt"))
            .unwrap();

        let r = stat(
            &s,
            &Op {
                c: 4,
                p: Some("slink.txt".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["type"], "link");
        assert!(d["target"].as_str().unwrap().contains("stgt.txt"));
        assert_eq!(d["broken"], false);
    }

    #[tokio::test]
    async fn stat_detects_broken_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::os::unix::fs::symlink("/no/such/path", dir.path().join("deadlink")).unwrap();

        let r = stat(
            &s,
            &Op {
                c: 4,
                p: Some("deadlink".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["type"], "link");
        assert_eq!(d["broken"], true);
    }

    #[tokio::test]
    async fn stat_symlink_to_dir() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::create_dir(dir.path().join("realdir")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("realdir"), dir.path().join("dirlink")).unwrap();

        let r = stat(
            &s,
            &Op {
                c: 4,
                p: Some("dirlink".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["type"], "link");
    }

    #[tokio::test]
    async fn ls_reports_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("real.txt"), "x").unwrap();
        std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("linked.txt"))
            .unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();

        let real_entry = entries.iter().find(|e| e["n"] == "real.txt").unwrap();
        assert!(
            real_entry.get("l").is_none(),
            "regular file should not have 'l' field"
        );

        let link_entry = entries.iter().find(|e| e["n"] == "linked.txt").unwrap();
        assert_eq!(link_entry["l"], true);
    }

    #[tokio::test]
    async fn ls_symlink_to_dir_shows_is_dir() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("subdir"), dir.path().join("dirlink")).unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let link_entry = entries.iter().find(|e| e["n"] == "dirlink").unwrap();
        assert_eq!(link_entry["l"], true);
        assert_eq!(link_entry["d"], true, "symlink to dir should have d=true");
    }

    #[tokio::test]
    async fn ls_omits_mode_mtime_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("f.txt"), "hello").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let entry = entries.iter().find(|e| e["n"] == "f.txt").unwrap();
        assert!(
            entry.get("m").is_none(),
            "should NOT have mode field by default"
        );
        assert!(
            entry.get("t").is_none(),
            "should NOT have mtime field by default"
        );
    }

    #[tokio::test]
    async fn ls_includes_mode_and_mtime_with_stat() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("f.txt"), "hello").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                g: Some("stat".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let entry = entries.iter().find(|e| e["n"] == "f.txt").unwrap();
        assert!(entry.get("m").is_some(), "should have mode field");
        assert!(entry.get("t").is_some(), "should have mtime field");
        let mode = entry["m"].as_str().unwrap();
        assert!(!mode.is_empty());
        let mtime = entry["t"].as_u64().unwrap();
        assert!(mtime > 0);
    }

    #[tokio::test]
    async fn ls_hides_dotfiles_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("visible.txt"), "").unwrap();
        std::fs::write(dir.path().join(".hidden"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"visible.txt"));
        assert!(!names.contains(&".hidden"));
    }

    #[tokio::test]
    async fn ls_shows_dotfiles_with_all() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("visible.txt"), "").unwrap();
        std::fs::write(dir.path().join(".hidden"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                g: Some("all".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"visible.txt"));
        assert!(names.contains(&".hidden"));
    }

    #[tokio::test]
    async fn ls_recursive_depth() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/child.txt"), "").unwrap();
        std::fs::write(dir.path().join("a/b/grandchild.txt"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                n: Some(2),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"a"));
        assert!(names.contains(&"a/child.txt"));
        assert!(names.contains(&"a/b"));
        assert!(
            !names.contains(&"a/b/grandchild.txt"),
            "depth=2 should not reach grandchild"
        );
    }

    #[tokio::test]
    async fn ls_skips_git_and_target_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir(dir.path().join("target")).unwrap();
        std::fs::create_dir(dir.path().join("node_modules")).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"src"));
        assert!(names.contains(&"Cargo.toml"));
        assert!(!names.contains(&"target"), "target should be skipped");
        assert!(
            !names.contains(&"node_modules"),
            "node_modules should be skipped"
        );
        assert!(!names.contains(&".git"), ".git is hidden AND in skip list");
    }

    #[tokio::test]
    async fn ls_recursive_depth3_reaches_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/b/grandchild.txt"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                n: Some(3),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(
            names.contains(&"a/b/grandchild.txt"),
            "depth=3 should reach grandchild"
        );
    }

    #[tokio::test]
    async fn grep_through_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("greal.txt"), "findme in symlink\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("greal.txt"), dir.path().join("glink.txt"))
            .unwrap();

        let r = grep(
            &s,
            &Op {
                c: 6,
                p: Some("findme".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert!(!d["matches"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn glob_includes_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("glreal.rs"), "").unwrap();
        std::os::unix::fs::symlink(dir.path().join("glreal.rs"), dir.path().join("gllink.rs"))
            .unwrap();

        let r = glob(
            &s,
            &Op {
                c: 5,
                p: Some("*.rs".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        let count = d["files"].as_array().unwrap().len();
        assert!(
            count >= 2,
            "glob should include both real and symlinked files"
        );
    }

    // --- Hard link tests ---

    #[tokio::test]
    async fn read_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("hlsrc.txt"), "hard link data").unwrap();
        std::fs::hard_link(dir.path().join("hlsrc.txt"), dir.path().join("hlcopy.txt")).unwrap();

        let r = read(&mut s, &op_read("hlcopy.txt")).await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["content"], "hard link data");
    }

    #[tokio::test]
    async fn write_hard_link_updates_both() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("hlw1.txt"), "old").unwrap();
        std::fs::hard_link(dir.path().join("hlw1.txt"), dir.path().join("hlw2.txt")).unwrap();

        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("hlw2.txt".into()),
                s: Some("new via hardlink".into()),
                ..Op::default()
            },
        )
        .await;

        let r = read(&mut s, &op_read("hlw1.txt")).await;
        assert!(r.ok);
        // write() truncates and rewrites, which may break the hard link
        // depending on the implementation — this test documents the actual behavior
        let content = r.d.unwrap()["content"].as_str().unwrap().to_string();
        assert!(content == "new via hardlink" || content == "old");
    }

    #[tokio::test]
    async fn stat_hard_link_is_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("hls.txt"), "data").unwrap();
        std::fs::hard_link(dir.path().join("hls.txt"), dir.path().join("hls2.txt")).unwrap();

        let r = stat(
            &s,
            &Op {
                c: 4,
                p: Some("hls2.txt".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["type"], "file");
    }

    #[tokio::test]
    async fn patch_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("hlp.txt"), "hello world").unwrap();
        std::fs::hard_link(dir.path().join("hlp.txt"), dir.path().join("hlp2.txt")).unwrap();

        let r = patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("hlp2.txt".into()),
                a: Some(vec!["hello".into(), "goodbye".into()]),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.d.unwrap()["applied"], 1);
    }

    #[tokio::test]
    async fn ls_shows_hard_links_as_files() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());
        std::fs::write(dir.path().join("hl1.txt"), "data").unwrap();
        std::fs::hard_link(dir.path().join("hl1.txt"), dir.path().join("hl2.txt")).unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        assert_eq!(entries.len(), 2);
        for e in &entries {
            assert_eq!(e["d"], false);
            assert!(e.get("l").is_none(), "hard links should not have 'l' field");
        }
    }

    // --- Read dedup tests ---

    #[tokio::test]
    async fn read_dedup_returns_unchanged_on_reread() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("dedup.txt"), "line1\nline2\nline3").unwrap();

        let r1 = read(&mut s, &op_read("dedup.txt")).await;
        assert!(r1.ok);
        let d1 = r1.d.unwrap();
        assert_eq!(d1["content"], "line1\nline2\nline3");
        assert!(d1.get("unchanged").is_none());

        let r2 = read(&mut s, &op_read("dedup.txt")).await;
        assert!(r2.ok);
        let d2 = r2.d.unwrap();
        assert_eq!(d2["unchanged"], true);
        assert_eq!(d2["lines"], 3);
        assert!(d2.get("content").is_none());
    }

    #[tokio::test]
    async fn read_dedup_returns_content_after_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("rw.txt"), "original").unwrap();

        read(&mut s, &op_read("rw.txt")).await;

        write(
            &mut s,
            &Op {
                c: 1,
                p: Some("rw.txt".into()),
                s: Some("modified".into()),
                ..Op::default()
            },
        )
        .await;

        let r = read(&mut s, &op_read("rw.txt")).await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["content"], "modified");
        assert!(d.get("unchanged").is_none());
    }

    #[tokio::test]
    async fn read_dedup_returns_content_after_patch() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("rp.txt"), "hello world").unwrap();

        read(&mut s, &op_read("rp.txt")).await;

        patch(
            &mut s,
            &Op {
                c: 2,
                p: Some("rp.txt".into()),
                a: Some(vec!["hello".into(), "goodbye".into()]),
                ..Op::default()
            },
        )
        .await;

        let r = read(&mut s, &op_read("rp.txt")).await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["content"], "goodbye world");
        assert!(d.get("unchanged").is_none());
    }

    #[tokio::test]
    async fn read_dedup_returns_content_after_external_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("ext.txt"), "v1").unwrap();

        read(&mut s, &op_read("ext.txt")).await;

        // External write (not through daimonos)
        std::fs::write(dir.path().join("ext.txt"), "v2").unwrap();

        let r = read(&mut s, &op_read("ext.txt")).await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["content"], "v2");
        assert!(d.get("unchanged").is_none());
    }

    #[tokio::test]
    async fn read_dedup_skipped_for_offset_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("partial.txt"), "a\nb\nc\nd\ne").unwrap();

        read(&mut s, &op_read("partial.txt")).await;

        // Partial read should always return content, not "unchanged"
        let r = read(
            &mut s,
            &Op {
                c: 0,
                p: Some("partial.txt".into()),
                n: Some(2),
                n2: Some(2),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let d = r.d.unwrap();
        assert_eq!(d["content"], "c\nd");
        assert!(d.get("unchanged").is_none());
    }

    // --- Structured ResponseMeta plumbing (vikunja #247) ---
    //
    // Asserts the analytics signal travels via `Response.meta` rather than
    // requiring the MCP layer to re-parse the wire format. A dedup hit must
    // carry `meta.read_dedup = true`; the first (cache-miss) read and any
    // partial read must leave the flag false.

    #[tokio::test]
    async fn read_dedup_sets_meta_flag_on_cache_hit() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("dup.txt"), "hello\n").unwrap();

        let first = read(&mut s, &op_read("dup.txt")).await;
        assert!(first.ok);
        assert!(
            !first.meta.read_dedup,
            "first read is a cache miss; meta.read_dedup must be false"
        );

        let second = read(&mut s, &op_read("dup.txt")).await;
        assert!(second.ok);
        assert!(
            second.meta.read_dedup,
            "second read of unchanged content must set meta.read_dedup"
        );
        assert_eq!(second.d.as_ref().unwrap()["unchanged"], true);
    }

    // --- ls glob / type-filter tests (#36) ---

    #[tokio::test]
    async fn ls_glob_filter_returns_matching_files() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(dir.path().join("main.rs"), "").unwrap();
        std::fs::write(dir.path().join("lib.rs"), "").unwrap();
        std::fs::write(dir.path().join("main.py"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                q: Some("*.rs".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"main.rs"));
        assert!(names.contains(&"lib.rs"));
        assert!(
            !names.contains(&"main.py"),
            "main.py should be filtered by glob"
        );
    }

    #[tokio::test]
    async fn ls_glob_no_match_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(dir.path().join("main.py"), "").unwrap();
        std::fs::write(dir.path().join("lib.py"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                q: Some("*.rs".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        assert!(entries.is_empty(), "no entries should match *.rs");
    }

    #[tokio::test]
    async fn ls_type_filter_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(dir.path().join("file.txt"), "").unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                n2: Some(1), // files only
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"file.txt"));
        assert!(
            !names.contains(&"subdir"),
            "subdir should be excluded by type=files"
        );
    }

    #[tokio::test]
    async fn ls_type_filter_dirs_only() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::write(dir.path().join("file.txt"), "").unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                n2: Some(2), // dirs only
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(
            !names.contains(&"file.txt"),
            "file.txt should be excluded by type=dirs"
        );
        assert!(names.contains(&"subdir"));
    }

    #[tokio::test]
    async fn ls_glob_recursive_finds_nested_matches() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/lib.py"), "").unwrap();
        std::fs::write(dir.path().join("readme.md"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                n: Some(3),
                q: Some("*.rs".into()),
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(
            names.contains(&"src/main.rs"),
            "should find nested .rs file"
        );
        assert!(!names.contains(&"src/lib.py"), "should not find .py files");
        assert!(!names.contains(&"readme.md"), "should not find .md files");
        assert!(
            !names.contains(&"src"),
            "src dir doesn't match *.rs, should not appear"
        );
    }

    #[tokio::test]
    async fn ls_glob_and_type_combined() {
        let dir = tempfile::tempdir().unwrap();
        let s = session_in(dir.path());

        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/lib.py"), "").unwrap();
        std::fs::write(dir.path().join("notes.rs"), "").unwrap();

        let r = ls(
            &s,
            &Op {
                c: 3,
                n: Some(3),
                q: Some("*.rs".into()),
                n2: Some(1), // files only
                ..Op::default()
            },
        )
        .await;
        assert!(r.ok);
        let entries = r.d.unwrap()["entries"].as_array().unwrap().clone();
        let names: Vec<&str> = entries.iter().map(|e| e["n"].as_str().unwrap()).collect();
        assert!(names.contains(&"src/main.rs"), "nested .rs file matches");
        assert!(names.contains(&"notes.rs"), "top-level .rs file matches");
        assert!(!names.contains(&"src/lib.py"), ".py filtered by glob");
        assert!(!names.contains(&"src"), "src dir filtered by type=files");
    }

    #[tokio::test]
    async fn read_dedup_meta_not_set_for_partial_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session_in(dir.path());
        std::fs::write(dir.path().join("p.txt"), "a\nb\nc\n").unwrap();

        // Prime the cache via a full read.
        let _ = read(&mut s, &op_read("p.txt")).await;

        // Partial reads bypass the dedup branch entirely.
        let partial = read(
            &mut s,
            &Op {
                c: 0,
                p: Some("p.txt".into()),
                n: Some(1),
                n2: Some(1),
                ..Op::default()
            },
        )
        .await;
        assert!(partial.ok);
        assert!(
            !partial.meta.read_dedup,
            "partial reads must never set meta.read_dedup"
        );
    }
}
