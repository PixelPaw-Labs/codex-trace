use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::BufRead;
use std::path::Path;
use std::time::SystemTime;

use super::compression::open_session_reader;
use super::entry::{extract_session_id, parse_line_value, RawEntry};
use super::mentions::referenced_thread_ids;
use super::spawn::parse_spawn_agent_output;

/// Lightweight session info for the picker list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
pub struct CodexSessionInfo {
    pub id: String,
    pub path: String,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub originator: Option<String>,
    pub model: Option<String>,
    pub cli_version: Option<String>,
    pub thread_name: Option<String>,
    pub turn_count: u32,
    pub start_time: String,
    pub end_time: Option<String>,
    pub total_tokens: Option<u64>,
    pub is_ongoing: bool,
    /// true when session_meta.source.subagent is set (system-spawned: review, memory_consolidation)
    pub is_external_worker: bool,
    /// true when this session's id appears in another session's spawned_worker_ids (inline collab worker)
    pub is_inline_worker: bool,
    /// The session that spawned this one, so the sidebar can draw it underneath its
    /// orchestrator instead of alongside it. Two sources, because neither covers every
    /// Codex version: the orchestrator's own `spawn_agent` output (`spawned_worker_ids`),
    /// and this session's `session_meta.parent_thread_id`. Multi-agent v2 (Codex v0.153.x)
    /// returns only a task path such as `{"task_name":"/root/batch_1"}` from `spawn_agent`,
    /// so for those the child's own metadata is the only link back to the orchestrator.
    /// The scan fills this in from metadata alone; `discover_sessions` then clears it when
    /// no scanned session has that id, leaving an orphan at the top level.
    pub parent_session_id: Option<String>,
    pub worker_nickname: Option<String>,
    pub worker_role: Option<String>,
    pub spawned_worker_ids: Vec<String>,
    /// "YYYY/MM/DD" derived from the file path
    pub date_group: String,
    /// Optional AI-generated title from external agent sessions (Codex v0.128.0+)
    pub ai_title: Option<String>,
    /// true when the session was started via `codex remote-control` (Codex v0.130.0+, PR #21424).
    /// Detected from originator == "remote-control" or source == "remote-control" in session_meta.
    pub is_headless: bool,
    /// true when the session has been archived via `codex archive` (Codex v0.136.0+).
    /// A trailing `session_archived` event sets this; a subsequent `session_unarchived` clears it.
    pub is_archived: bool,
    /// Approval mode from session_meta.ask_for_approval (Codex v0.144.0+, PR #30482).
    /// Known values: "suggest", "auto-edit", "full-auto", "writes" (new in v0.144.0).
    /// Checked against upstream (PR #36373, #37057): v0.147.0's `--approve-for-me`
    /// flag and v0.146.1's cyber-model auto-review defaults do NOT add a new value
    /// here — both route through the existing "on-request" policy plus a separate
    /// auto-review-reviewer setting, not a new ask_for_approval string. Parsing
    /// below is already a permissive passthrough, so no new value is expected.
    /// Null for sessions predating v0.144.0 or when the field is absent.
    pub approval_mode: Option<String>,
    /// Codex v0.146.0 (PRs #34621, #35220): thread ID this rollout's paginated history
    /// inherits from, read from session_meta.payload.history_base.thread_id. Distinct from
    /// the per-turn `forked_from_thread_id` and compaction `lineage_id` fields — this one
    /// marks a whole rollout file as a continuation of another paginated thread's history.
    /// Null for legacy-history sessions or paginated threads with no inherited prefix.
    pub history_base_thread_id: Option<String>,
    /// Thread ID this session was forked from, read from `session_meta.payload.forked_from_id`
    /// — the app-server's `SessionConfiguredEvent.forked_from_id`, persisted verbatim into the
    /// rollout's `session_meta` line by `codex-rs/rollout/src/recorder.rs`. This field on
    /// `SessionMeta` predates Codex v0.148.0, but `codex exec fork` (new subcommand) and
    /// `codex exec resume` (Codex v0.148.0+, PR #37367, issue #238) are the first `codex exec`
    /// code paths to populate it — it was previously hardcoded to `None` in
    /// `codex-rs/exec/src/lib.rs`. Session-level signal, distinct from the per-turn
    /// `forked_from_thread_id` on `CodexTurn` (sourced from `task_started`).
    /// Null for non-forked sessions.
    pub forked_from_thread_id: Option<String>,
    /// Codex v0.150.0 (PRs #40308, #40315): thread IDs of other Codex tasks `@`-mentioned from
    /// the TUI composer in this session's `user_message` events. Distinct from
    /// `spawned_worker_ids` — a task mention is a live reference to an existing,
    /// independently spawned task, not a child spawned by this session. Empty for sessions
    /// with no task mentions and for pre-v0.150.0 sessions.
    pub mentioned_thread_ids: Vec<String>,
    /// Codex v0.156.0 (worktree support enabled by default; issue #302): the thread that
    /// owns this session's Git worktree checkout, when `cwd` is one. Unlike every other
    /// lineage field above, this is not read from `session_meta` — the app-server's
    /// `SessionConfiguredEvent` carries no worktree field, so `session_meta` never gets one
    /// either. Codex instead writes the owner into a `codex-thread.json` sidecar
    /// (`{"version":_,"ownerThreadId":_}`) inside the worktree's own private git-dir, found
    /// the same way plain `git` finds it for any linked worktree: `cwd`/`.git` is a file
    /// (not a directory) whose content is `gitdir: <path>`. Folded into `parent_session_id`
    /// by `finalize()` so a worktree session nests under its owner like any other child.
    /// Null when `cwd` is not a worktree checkout, or its owner file cannot be read.
    pub worktree_owner_thread_id: Option<String>,
}

/// Scan a sessions directory recursively for all rollout-*.jsonl files.
/// Returns CodexSessionInfo sorted by filename descending (newest first).
///
/// Note on Codex v0.146.0 ephemeral/temporary forks (issue #210): the app-server keeps
/// ephemeral forked threads "pathless" and never materializes them to a rollout file, so
/// they cannot appear here and need no explicit filtering — this scanner only ever sees
/// files that were actually written to `sessions_dir`.
///
/// Note on Codex v0.147.0 persistent thread sections (issue #220): PRs #35722/#36007/
/// #36380 added `threadSection/*` app-server methods backed by new SQLite migrations
/// (`codex-rs/state/migrations/0045_threads_section.sql`, `0046_threads_section_order.sql`).
/// Reading the upstream source (`codex-rs/thread-store/src/local/read_thread.rs`,
/// `state_db.rs`) confirms a thread's `section`/`section_position`/`section_entered_at`
/// are always joined from local SQLite state at read time — `session_meta` itself only
/// contributes `id`/`forked_from_id`/`parent_thread_id`/`history_mode` to that join, and
/// `codex-rs/rollout/src/recorder.rs`'s former `is_pinned` parameter was renamed to
/// `section` but stayed `None` at every rollout-facing call site. No `section*` field is
/// ever written to the rollout JSONL, so there is nothing here to parse; a user's manual
/// section organization in the Codex TUI simply isn't reflected in codex-trace's own
/// `date_group` grouping. Known limitation, not a parsing gap.
///
/// Note on Codex v0.147.0 incremental transcript browsing (issue #220): PRs #36948/#36950
/// paginate transcript *rendering* inside the TUI (`codex-rs/tui/src/app/history_pagination.rs`,
/// `pager_overlay.rs`) on top of the app-server pagination protocol v0.146.0 already
/// introduced (see the `history_base_thread_id` field above, issue #210). Neither PR
/// touches `codex-rs/rollout` or adds any rollout field — confirmed by diffing both PRs'
/// changed files — so this scanner needs no changes for it.
///
/// Note on Codex v0.160.0 projectless TUI sessions (issue #341): PR #49160 lets a session
/// start in a directory that isn't a recognized Codex "project" (no saved trust decision,
/// no `project_root_markers` match), applying workspace-write defaults instead of prompting.
/// Confirmed against the upstream PR's changed-file list that this is purely a
/// `codex-rs/tui`/config-layer concern — it touches no file under `codex-rs/rollout` or
/// `codex-rs/protocol`, so a projectless session's `session_meta` line has the exact same
/// shape as any other: `cwd` (required, never null) is still the real directory Codex was
/// started in. This scanner never keyed discovery or `date_group` off a project directory
/// in the first place — it walks `sessions_dir` by date, and `cwd` is read as `Option<String>`
/// purely for display, search matching, and `resolve_worktree_owner_thread_id` below, which
/// already treats a non-worktree `cwd` (including one with no `.git` at all) as "not a
/// worktree" rather than an error. No code changes needed; see
/// `discover_sessions_groups_a_projectless_session_like_any_other` for the regression check.
///
/// Note on Codex v0.169.0 explicit project trust in non-interactive runs (issue #389): PR
/// #60041 keeps project configuration and MCP servers disabled for `codex exec`/`codex
/// review` runs in an untrusted directory, even with `--sandbox workspace-write` — callers
/// must now pass `--trust` to enable them. Confirmed against the upstream PR's changed-file
/// list (`codex-rs/cli/src/main.rs`, `codex-rs/config/src/loader/mod.rs`,
/// `codex-rs/config/src/state.rs`, `codex-rs/core/src/config/mod.rs`,
/// `codex-rs/exec/src/cli.rs`, `codex-rs/exec/src/lib.rs`) that this is purely a
/// config/CLI-layer gate — it touches no file under `codex-rs/rollout` or
/// `codex-rs/protocol`. The new disabled-project-config warning is an `eprintln!` to the
/// exec process's stderr, never written to the rollout JSONL. The only observable effect on
/// a trace is fewer MCP tool call events (MCP servers never start) and no project-level
/// config layer applied — this scanner, the tool-call classifier, and the session parser
/// never assumed `--sandbox workspace-write` implies either, so none need changes. See
/// `discover_sessions_handles_untrusted_exec_run_like_any_other` for the regression check.
///
/// Note on Codex v0.169.0 opt-in terminal workspace side-chat tabs (issue #391): PRs #59784/
/// #60152/#60181 let the sidebar hold multiple switchable side-chat tabs, with a saved chat
/// reopenable after restart. Reading `codex-rs/tui/src/app_server_session.rs` and
/// `codex-rs/protocol/src/protocol.rs` at the `rust-v0.169.0` tag resolves the storage
/// question directly: `SideChatStorage::configure_fork` sets `config.ephemeral = true` for an
/// unsaved ("Temporary") side chat, so it stays "pathless" and is never materialized to a
/// rollout file at all — the same ephemeral-fork behavior already covered by the v0.146.0
/// note above (issue #210). A saved ("Attached") side chat sets `ephemeral = false` and goes
/// through the same `RolloutRecorder` path as any other thread, landing in this same
/// `sessions_dir` as an ordinary `rollout-*.jsonl` file. Its `session_meta` gains two new
/// fields this scanner never reads (`attached_thread: bool`, and `thread_source` serialized
/// as the plain string `"tui_side_chat"`), so there is nothing here that could break on them,
/// plus the existing `forked_from_id` pointing at the parent conversation — already surfaced
/// as `forked_from_thread_id` by the v0.148.0 handling below. No parser change needed: a
/// saved side chat is discovered like any other session. It does land as a flat, top-level
/// entry rather than nested under its parent, because nesting here is driven only by
/// `parent_thread_id`/`spawned_worker_ids`, which a fork never sets — the same flat placement
/// `codex exec fork` sessions already get. See
/// `discover_sessions_v0169_attached_side_chat_is_discovered_like_any_other_session` for the
/// regression check.
///
/// Note on Codex v0.171.0 SQLite-backed thread-list state database (issue #411): PRs
/// #61727/#61730 add targeted indexes (`codex-rs/state/migrations/0063_thread_listing_indexes.sql`,
/// renumbered to `0064` by #61730) so the app-server's own default and attached thread
/// listings can be served straight from SQLite; #61928 wraps the shared single-permit
/// semaphore guarding those listings in a new `ThreadListState`; #62138 has the TUI's chat/
/// task analytics request root threads with `useStateDbOnly` first, falling back to a full
/// filesystem-repairing listing only on a `-32603` error; #61955 bounds the TUI's own
/// `read_thread` MCP tool (the `@`-mention lookup already covered by `mentions.rs`, issue
/// #210) to the newest 20 items per turn. #61866 ("Preserve SQLite row metadata in thread
/// listings") is the only one of the six that touches `codex-rs/rollout` at all, and only to
/// change `recorder::thread_item_from_state_metadata` from private to crate-public — a row-
/// to-summary projection used by the app-server's own `thread/list` response, not a change
/// to what `RolloutRecorder` writes. None of the six touch `codex-rs/rollout`'s write path
/// or `codex-rs/protocol`'s wire types: the SQLite state database is an app-server-internal
/// index that accelerates the TUI's own listing, search, and analytics RPCs, never a
/// replacement for the rollout JSONL file as the record of a session. Every session is still
/// written to `sessions_dir` in full regardless of that index, so this scanner's directory
/// walk keeps finding every session the CLI itself lists — it was never coupled to the
/// app-server's listing RPCs or its SQLite state in the first place. See
/// `discover_sessions_v0171_state_database_session_discovers_like_any_other` for the
/// regression check.
pub fn discover_sessions(sessions_dir: &Path) -> Result<Vec<CodexSessionInfo>, String> {
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }

    discover_sessions_streaming(sessions_dir, |_| true)
}

/// What a walk in progress has to show for itself.
pub struct ScanUpdate<'a> {
    /// Every session read so far, ordered and linked as the picker wants them, so a
    /// caller can put them on screen before the walk reaches the end.
    ///
    /// Unchanged between the updates that arrive part-way through a single file.
    pub sessions: &'a [CodexSessionInfo],
    /// Session files finished so far, including any that turned out not to parse.
    pub files_read: usize,
    /// Bytes read so far. The honest measure of how much work is left: one session
    /// file can be tens of gigabytes and thousands of others a few kilobytes each.
    pub bytes_read: u64,
}

/// [`discover_sessions`], reporting each file as it goes.
///
/// A cold walk of a real sessions directory runs for minutes, and until it finished the
/// picker had nothing to show. `on_file` is called after every file with everything read
/// up to that point; the caller decides how often to act on it, and returns false to stop
/// the walk. Directories are walked newest-day-first, so the sessions a user is most
/// likely looking for arrive first.
pub fn discover_sessions_streaming(
    sessions_dir: &Path,
    mut on_file: impl FnMut(ScanUpdate<'_>) -> bool,
) -> Result<Vec<CodexSessionInfo>, String> {
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }

    let mut scanned: Vec<CodexSessionInfo> = Vec::new();
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    let mut counted = ScanCounts::default();
    let completed = collect_jsonl_files(
        sessions_dir,
        &mut scanned,
        &mut seen,
        &mut |sessions, counted: &ScanCounts| {
            on_file(ScanUpdate {
                sessions,
                files_read: counted.files,
                bytes_read: counted.bytes,
            })
        },
        &mut counted,
    )?;
    // Forget files this walk did not find, and keep what it did across restarts. Only a
    // walk that ran to the end knows what is missing; pruning after a stopped one would
    // drop every entry it had not reached yet.
    if completed {
        super::scan_cache::retain_and_persist(sessions_dir, &seen);
    }

    Ok(finalize(&scanned))
}

/// Put a set of scanned sessions in the order the picker draws them, and hang each one
/// off the session that spawned it.
///
/// Takes a copy rather than reordering in place: a walk still in progress keeps calling
/// this on what it has so far, and resolving lineage consumes the raw parent id recorded
/// on each session — a child whose orchestrator has not been reached yet has to keep it.
pub fn finalize(scanned: &[CodexSessionInfo]) -> Vec<CodexSessionInfo> {
    let mut infos = scanned.to_vec();

    // Sort newest first (ISO timestamp in filename is lexicographically sortable)
    infos.sort_by(|a, b| file_name_of(&b.path).cmp(file_name_of(&a.path)));

    // Second pass: hang every session off the one that spawned it. An orchestrator names
    // its inline collab workers in `spawned_worker_ids`; a subagent names its orchestrator
    // in its own `session_meta`. The first link wins where both exist, and a parent this
    // scan never saw is dropped so the child stays at the top level.
    use std::collections::{HashMap, HashSet};
    let known_ids: HashSet<String> = infos.iter().map(|s| s.id.clone()).collect();
    let spawn_parents: HashMap<String, String> = infos
        .iter()
        .flat_map(|parent| {
            parent
                .spawned_worker_ids
                .iter()
                .map(|worker_id| (worker_id.clone(), parent.id.clone()))
        })
        .collect();
    for info in &mut infos {
        let id = info.id.clone();
        info.is_inline_worker = spawn_parents.contains_key(&id);
        let from_meta = info.parent_session_id.take();
        let from_worktree = info.worktree_owner_thread_id.clone();
        info.parent_session_id = spawn_parents
            .get(&id)
            .cloned()
            .or(from_meta)
            .or(from_worktree)
            .filter(|parent| *parent != id && known_ids.contains(parent));
    }

    infos
}

fn file_name_of(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
}

/// How many session files `sessions_dir` holds and how many bytes they come to,
/// without opening any of them.
///
/// Reading a session file is the expensive part of discovery; listing directory entries
/// and asking their size is not, so this is what gives a progress bar something to count
/// against. Bytes matter as much as files: a directory of three thousand small sessions
/// and one 22GB one is most of the way through by file count while almost none of the
/// reading is done.
pub fn measure_session_files(sessions_dir: &Path) -> (usize, u64) {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return (0, 0);
    };
    let mut files = 0;
    let mut bytes = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let (sub_files, sub_bytes) = measure_session_files(&path);
            files += sub_files;
            bytes += sub_bytes;
        } else if is_session_file(&path) {
            files += 1;
            bytes += file_len(&path);
        }
    }
    (files, bytes)
}

/// How many top-level sessions a date has, for the sidebar's group headers. Counted over
/// the whole match so the header is right before the rows under it have been fetched.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DateGroupCount {
    pub date_group: String,
    pub count: usize,
}

/// How far the background walk of the sessions directory has got.
///
/// A cold walk of a large directory runs for minutes. The picker draws what has been
/// read so far and shows a progress bar from these numbers, rather than sitting blank
/// until the end.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexProgress {
    /// Session files read so far.
    pub files_read: usize,
    /// Session files the directory holds, counted before any of them were read. Zero
    /// until the count finishes, which takes milliseconds.
    pub total_files: usize,
    /// Bytes read so far. How full the bar is, because file counts lie: one session can
    /// be 22GB and three thousand others a few kilobytes each, so a walk can be 90% of
    /// the way through by files with almost all the reading still ahead of it.
    pub bytes_read: u64,
    /// Bytes the directory's session files come to.
    pub total_bytes: u64,
    /// False while a walk is still running. The picker hides the progress bar on true.
    pub done: bool,
}

/// A slice of the discovered sessions, described well enough that the UI can show a
/// correct header and know how much more there is without holding the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionPage {
    pub sessions: Vec<CodexSessionInfo>,
    /// How many sessions match, not how many are in `sessions`.
    pub total: usize,
    pub groups: Vec<DateGroupCount>,
    /// How much of the directory these sessions came from. `sessions` is everything
    /// matching that has been read so far, which is not the whole directory until
    /// `index.done`.
    pub index: IndexProgress,
}

/// Whether `session` matches what the user typed. Name, id and working directory, the
/// same three fields the picker's search box has always looked at.
fn matches_query(session: &CodexSessionInfo, needle: &str) -> bool {
    let haystacks = [
        session.thread_name.as_deref().unwrap_or(""),
        session.id.as_str(),
        session.cwd.as_deref().unwrap_or(""),
    ];
    haystacks.iter().any(|h| h.to_lowercase().contains(needle))
}

/// Narrow `sessions` to those matching `query`, then take at most `limit` of them
/// starting at `offset`.
///
/// Matching and counting happen over the whole list rather than over the slice: the UI
/// asks for one batch at a time, and a search that only looked at the batches already
/// fetched would quietly miss most of the directory.
pub fn page_of(
    sessions: Vec<CodexSessionInfo>,
    query: Option<&str>,
    offset: usize,
    limit: Option<usize>,
    index: IndexProgress,
) -> SessionPage {
    let needle = query.map(|q| q.trim().to_lowercase()).unwrap_or_default();
    let matched: Vec<CodexSessionInfo> = if needle.is_empty() {
        sessions
    } else {
        sessions
            .into_iter()
            .filter(|s| matches_query(s, &needle))
            .collect()
    };

    // Sessions with a parent are drawn under it rather than as rows of their own, so
    // counting them here would make every group header read higher than the tree shows.
    // Keyed rather than run-length counted, to match the tree: it groups through a Map,
    // so a date that turns up again further down the list lands in the same group.
    let mut counts: indexmap::IndexMap<&str, usize> = indexmap::IndexMap::new();
    for session in matched.iter().filter(|s| s.parent_session_id.is_none()) {
        let date_group = if session.date_group.is_empty() {
            "unknown"
        } else {
            session.date_group.as_str()
        };
        *counts.entry(date_group).or_insert(0) += 1;
    }
    let groups = counts
        .into_iter()
        .map(|(date_group, count)| DateGroupCount {
            date_group: date_group.to_string(),
            count,
        })
        .collect();

    let total = matched.len();
    let taken = matched
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect();

    SessionPage {
        sessions: taken,
        total,
        groups,
        index,
    }
}

/// Whether `path` is a session rollout this scanner should read.
///
/// Codex's background rollout compression worker (codex-rs/rollout/src/compression.rs,
/// present since v0.137.0 and still active as of v0.146.0's #34566) replaces a cold
/// `rollout-*.jsonl` file with a `rollout-*.jsonl.zst` sibling and removes the plain
/// file. Without recognizing the compressed suffix, discovery silently drops any
/// session Codex has compressed — it just vanishes from the list with no indication.
fn is_session_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name.starts_with("rollout-") {
        return false;
    }
    match name
        .strip_suffix(".jsonl.zst")
        .map(|stem| format!("{stem}.jsonl"))
    {
        // A plain sibling briefly coexists with its compressed copy while Codex
        // materializes it back for append; skip the compressed copy in that case so
        // the session isn't counted twice.
        Some(plain_name) => !path.with_file_name(plain_name).exists(),
        None => name.ends_with(".jsonl"),
    }
}

/// Directory entries newest first, so a walk reaches today's sessions before last
/// month's and a picker drawn mid-walk shows the rows a user actually came for.
/// Both date directories and rollout filenames lead with an ISO date, which sorts
/// lexicographically.
fn entries_newest_first(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<std::path::PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths
        .sort_by(|a, b| file_name_of(&b.to_string_lossy()).cmp(file_name_of(&a.to_string_lossy())));
    paths
}

/// How much of a walk is done.
#[derive(Debug, Clone, Copy, Default)]
struct ScanCounts {
    files: usize,
    bytes: u64,
}

/// Walk `dir`, returning false when `on_progress` asked to stop before the end.
fn collect_jsonl_files(
    dir: &Path,
    infos: &mut Vec<CodexSessionInfo>,
    seen: &mut Vec<std::path::PathBuf>,
    on_progress: &mut impl FnMut(&[CodexSessionInfo], &ScanCounts) -> bool,
    counted: &mut ScanCounts,
) -> Result<bool, String> {
    for path in entries_newest_first(dir) {
        if path.is_dir() {
            if !collect_jsonl_files(&path, infos, seen, on_progress, counted)? {
                return Ok(false);
            }
            continue;
        }
        if !is_session_file(&path) {
            continue;
        }

        seen.push(path.clone());

        // Reading the file is the whole cost of discovery, so anything that has
        // not changed since it was last scanned is served without opening it.
        let mut stop = false;
        if let Some(cached) = super::scan_cache::get(&path) {
            let mut info = cached.info;
            if cached.needs_lineage {
                info.parent_session_id = scan_parent_thread_id(&path);
                super::scan_cache::put_lineage(&path, info.parent_session_id.clone());
            }
            if cached.needs_worktree_scan {
                info.worktree_owner_thread_id =
                    resolve_worktree_owner_thread_id(info.cwd.as_deref());
                super::scan_cache::put_worktree_owner(&path, info.worktree_owner_thread_id.clone());
            }
            // Nothing was read, but the bar counts a cached file as covered ground.
            counted.bytes += file_len(&path);
            infos.push(info);
        } else {
            // Reported from inside the read: one session file can be tens of gigabytes,
            // and waiting until it is finished leaves the bar frozen for minutes.
            let mut read_bytes = 0u64;
            let scanned = {
                let counted_bytes = counted.bytes;
                let mut report = |delta: u64| {
                    read_bytes += delta;
                    counted.bytes = counted_bytes + read_bytes;
                    stop = stop || !on_progress(infos, counted);
                };
                scan_session_file(&path, &mut report)
            };
            if let Some(info) = scanned {
                super::scan_cache::put(&path, &info);
                infos.push(info);
            }
        }

        counted.files += 1;
        if stop || !on_progress(infos, counted) {
            return Ok(false);
        }
    }

    Ok(true)
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Read just the orchestrator link off a session's first line.
///
/// For a session cached by a build that never looked for one. A full rescan would
/// answer the same question by reading every line of a file that can be hundreds of
/// megabytes; `session_meta` is line one, so this stops there.
fn scan_parent_thread_id(path: &Path) -> Option<String> {
    let reader = open_session_reader(path).ok()?;
    let first = reader
        .lines()
        .map_while(Result::ok)
        .find(|line| !line.trim().is_empty())?;
    let entry = RawEntry::parse(&first)?;
    if entry.entry_type != "session_meta" {
        return None;
    }
    parent_thread_id(&entry.payload)
}

/// Extract date group (YYYY/MM/DD) from the file path.
/// Path structure: .../sessions/YYYY/MM/DD/rollout-*.jsonl
fn date_group_from_path(path: &Path) -> String {
    path.parent()
        .and_then(|p| {
            let dd = p.file_name()?.to_str()?;
            let mm = p.parent()?.file_name()?.to_str()?;
            let yyyy = p.parent()?.parent()?.file_name()?.to_str()?;
            Some(format!("{yyyy}/{mm}/{dd}"))
        })
        .unwrap_or_default()
}

/// Quickly scan a JSONL file for session metadata without full parsing.
///
/// Streams the file line-by-line (decompressing zstd transparently) so peak
/// memory stays bounded to a single line — session files can be hundreds of
/// megabytes, and slurping every file into memory during discovery spiked RSS.
/// How much of a file to read between calls to a scan's progress callback. Session
/// files run to tens of gigabytes; reporting only once a file is finished leaves a
/// progress bar frozen for minutes on one of those, and gives a throttle nothing to
/// hold back in between.
const SCAN_REPORT_BYTES: u64 = 4 * 1024 * 1024;

fn scan_session_file(path: &Path, on_bytes: &mut impl FnMut(u64)) -> Option<CodexSessionInfo> {
    let reader = open_session_reader(path).ok()?;
    let mut lines = reader
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty());

    let first_line = lines.next()?;
    let first: Value = parse_line_value(&first_line)?;

    // Skip state placeholders
    if first.get("record_type").and_then(|t| t.as_str()) == Some("state") {
        return None;
    }

    let entry = RawEntry::parse(&first_line)?;
    let payload = &entry.payload;
    let raw = &entry.raw;

    let (
        id,
        start_time,
        cwd,
        originator,
        cli_version,
        git_branch,
        _instructions,
        is_external_worker,
        is_headless,
        worker_nickname,
        worker_role,
        ai_title,
        meta_archived,
        approval_mode,
        history_base_thread_id,
        forked_from_thread_id,
        parent_thread_id,
    ) = match entry.entry_type.as_str() {
        "session_meta" => {
            let id = extract_session_id(payload);
            let start_time = str_field(payload, "timestamp");
            let cwd = opt_str(payload, "cwd");
            let originator = opt_str(payload, "originator");
            let cli_version = opt_str(payload, "cli_version");
            let git_branch = payload
                .get("git")
                .and_then(|g| g.get("branch"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let instructions: Option<String> = None; // not needed for picker
                                                     // source.subagent present ⟹ this is a system-spawned external worker
            let is_external_worker = payload
                .get("source")
                .and_then(|s| s.get("subagent"))
                .is_some();
            // Codex v0.130.0 (PR #21424): `codex remote-control` starts headless app-server
            // sessions. The originator or source field is set to "remote-control" for these.
            let is_headless = payload
                .get("originator")
                .and_then(|v| v.as_str())
                .map(|s| s == "remote-control")
                .unwrap_or(false)
                || payload
                    .get("source")
                    .and_then(|v| v.as_str())
                    .map(|s| s == "remote-control")
                    .unwrap_or(false);
            let (worker_nickname, worker_role) = worker_metadata(payload);
            let ai_title = payload
                .get("ai-title")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            // Codex v0.136.0: session_meta may carry archived: true when the session
            // was archived before this scan (e.g. archived then re-opened in another run).
            let meta_archived = payload
                .get("archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // Codex v0.144.0 (PR #30482): approval mode captured in session_meta.
            let approval_mode = payload
                .get("ask_for_approval")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            // Codex v0.146.0 (PRs #34621, #35220): a paginated rollout continuing another
            // thread's history carries session_meta.history_base.thread_id pointing at the
            // source rollout. This is the lineage-chain marker for session-tree reconstruction
            // across paginated forks — separate from the per-turn forked_from_thread_id.
            let history_base_thread_id = payload
                .get("history_base")
                .and_then(|b| b.get("thread_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            // Codex v0.148.0 (PR #37367, issue #238): session_meta.forked_from_id is the
            // app-server's SessionConfiguredEvent.forked_from_id, persisted verbatim into the
            // rollout. Verified against codex-rs/rollout/src/recorder.rs and
            // codex-rs/protocol/src/protocol.rs's SessionMeta struct — real signal for any
            // forked or fork-descended thread, including codex exec fork/resume sessions.
            let forked_from_thread_id = payload
                .get("forked_from_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let parent_thread_id = parent_thread_id(payload);
            (
                id,
                start_time,
                cwd,
                originator,
                cli_version,
                git_branch,
                instructions,
                is_external_worker,
                is_headless,
                worker_nickname,
                worker_role,
                ai_title,
                meta_archived,
                approval_mode,
                history_base_thread_id,
                forked_from_thread_id,
                parent_thread_id,
            )
        }
        "session_meta_root" => {
            let id = str_field(raw, "id");
            let start_time = str_field(raw, "timestamp");
            let git_branch = raw
                .get("git")
                .and_then(|g| g.get("branch"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            (
                id, start_time, None, None, None, git_branch, None, false, false, None, None, None,
                false, None, None, None, None,
            )
        }
        _ => return None,
    };

    if id.is_empty() {
        return None;
    }

    // Quick scan remaining lines for turn count, model, thread_name, tokens, end_time
    let mut turn_count: u32 = 0;
    let mut model: Option<String> = None;
    let mut thread_name: Option<String> = None;
    let mut total_tokens: Option<u64> = None;
    let mut end_time: Option<String> = None;
    let mut spawned_worker_ids: Vec<String> = Vec::new();
    let mut mentioned_thread_ids: Vec<String> = Vec::new();
    let mut pending_spawn_call_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut is_ongoing = true;
    let mut has_session_end = false;
    // Codex v0.136.0: track archived state; initialised from session_meta.archived.
    let mut is_archived = meta_archived;

    // The metadata line was read before this loop, so its bytes start the tally.
    let mut unreported_bytes = first_line.len() as u64 + 1;
    for line in lines {
        // Counted before anything else, so a run of lines this scanner ignores still
        // moves the bar and still earns the walk its pause.
        unreported_bytes += line.len() as u64 + 1;
        if unreported_bytes >= SCAN_REPORT_BYTES {
            on_bytes(unreported_bytes);
            unreported_bytes = 0;
        }
        if line.trim().is_empty() {
            continue;
        }
        let Some(v) = parse_line_value(&line) else {
            continue;
        };

        let t = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match t {
            "session_end" => {
                has_session_end = true;
                is_ongoing = false;
                if end_time.is_none() {
                    end_time = v
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                }
            }
            // Codex v0.136.0: archive/unarchive commands append these events.
            // The last event wins so a session can be toggled multiple times.
            "session_archived" => is_archived = true,
            "session_unarchived" => is_archived = false,
            "event_msg" => {
                let pt = v
                    .get("payload")
                    .and_then(|p| p.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                // Codex v0.150.0 (PRs #40308, #40315): a user_message's task-mention encoding
                // may reference other tasks regardless of which turn it opens/continues, so
                // this scan runs unconditionally rather than only on the turn_count == 0 arm
                // below.
                if pt == "user_message" {
                    if let Some(message) = v
                        .get("payload")
                        .and_then(|p| p.get("message"))
                        .and_then(|m| m.as_str())
                    {
                        for thread_id in referenced_thread_ids(message) {
                            push_unique(&mut mentioned_thread_ids, thread_id);
                        }
                    }
                }
                match pt {
                    "task_started" => {
                        turn_count += 1;
                        if !has_session_end {
                            is_ongoing = true;
                        }
                        end_time = None;
                    }
                    "user_message" if turn_count == 0 => {
                        turn_count += 1;
                        if !has_session_end {
                            is_ongoing = true;
                        }
                        end_time = None;
                    }
                    "task_complete" => {
                        is_ongoing = false;
                        let payload = v.get("payload").unwrap_or(&Value::Null);
                        end_time = payload
                            .get("completed_at")
                            .and_then(|v| v.as_f64())
                            .map(|ts| {
                                use chrono::{DateTime, Utc};
                                DateTime::<Utc>::from_timestamp(ts as i64, 0)
                                    .map(|dt| dt.to_rfc3339())
                                    .unwrap_or_default()
                            })
                            .or_else(|| {
                                v.get("timestamp")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string())
                            });
                        // Codex v0.128.0: task_complete may carry prompt_tokens/completion_tokens/total_tokens.
                        // Use as fallback when no token_count event was seen.
                        if total_tokens.is_none() {
                            total_tokens = payload
                                .get("total_tokens")
                                .and_then(|v| v.as_u64())
                                .or_else(|| {
                                    let p =
                                        payload.get("prompt_tokens").and_then(|v| v.as_u64())?;
                                    let c = payload
                                        .get("completion_tokens")
                                        .and_then(|v| v.as_u64())?;
                                    Some(p + c)
                                });
                        }
                    }
                    "turn_aborted" => {
                        is_ongoing = false;
                        end_time = v
                            .get("timestamp")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                    }
                    "token_budget_abort" | "inference_stream_cancelled" => {
                        // v0.142.0+: budget exhausted or inference cancelled — turn is done.
                        // v0.143.0 reliably preserves these on disk during shutdown.
                        is_ongoing = false;
                        end_time = v
                            .get("timestamp")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                    }
                    "error" => {
                        // `EventMsg::Error` always ends the turn (unlike `Warning`, which
                        // doesn't) — including Codex v0.163.0's non-retryable
                        // `ResponseIncomplete` terminal error (PR openai/codex#53451),
                        // which has no dedicated wire event and surfaces as this generic
                        // `error`. Treat it as turn-terminating so the session doesn't
                        // linger as "ongoing" in the session list.
                        is_ongoing = false;
                        end_time = v
                            .get("timestamp")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                    }
                    "token_count" => {
                        if let Some(info) = v
                            .get("payload")
                            .and_then(|p| p.get("info"))
                            .filter(|v| !v.is_null())
                        {
                            if let Some(ttu) = info.get("total_token_usage") {
                                total_tokens = ttu.get("total_tokens").and_then(|v| v.as_u64());
                            }
                        }
                    }
                    "thread_name_updated" => {
                        thread_name = v
                            .get("payload")
                            .and_then(|p| p.get("thread_name"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                    }
                    "collab_agent_spawn_end" => {
                        // v0.131.0+ (PR #22268): field renamed new_thread_id → new_session_id
                        if let Some(new_id) = v
                            .get("payload")
                            .and_then(|p| {
                                p.get("new_thread_id").or_else(|| p.get("new_session_id"))
                            })
                            .and_then(|v| v.as_str())
                        {
                            push_unique(&mut spawned_worker_ids, new_id.to_string());
                        }
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let payload = v.get("payload").unwrap_or(&Value::Null);
                match payload.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "function_call"
                        if payload.get("name").and_then(|v| v.as_str()) == Some("spawn_agent") =>
                    {
                        if let Some(call_id) = payload.get("call_id").and_then(|v| v.as_str()) {
                            pending_spawn_call_ids.insert(call_id.to_string());
                        }
                    }
                    "function_call_output" => {
                        let Some(call_id) = payload.get("call_id").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if !pending_spawn_call_ids.contains(call_id) {
                            continue;
                        }
                        if let Some(output) = output_text(payload) {
                            if let Some(spawn) = parse_spawn_agent_output(&output) {
                                push_unique(&mut spawned_worker_ids, spawn.agent_id);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "turn_context" => {
                // Always overwrite — spec says "most recent turn_context.payload.model"
                let m = v
                    .get("payload")
                    .and_then(|p| p.get("model"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                if m.is_some() {
                    model = m;
                }
            }
            _ => {}
        }
    }

    // Also count user_message events for old format (no task_started)
    // We already handle that above by incrementing on first "user_message"
    // For accuracy, re-scan and count task_started events specifically
    // (already done in the loop above — task_started increments turn_count)

    // Sessions with no turns have no active task — not ongoing regardless of event stream.
    if turn_count == 0 {
        is_ongoing = false;
    }

    // Validate with file mtime: sessions last modified more than 60 seconds ago
    // cannot be actively processing a turn, regardless of missing task_complete events.
    // Many older CLI versions didn't emit task_complete, causing false positives otherwise.
    if is_ongoing && !has_session_end {
        const ONGOING_THRESHOLD_SECS: u64 = 60;
        if let Ok(metadata) = fs::metadata(path) {
            if let Ok(modified) = metadata.modified() {
                if let Ok(elapsed) = SystemTime::now().duration_since(modified) {
                    if elapsed.as_secs() > ONGOING_THRESHOLD_SECS {
                        is_ongoing = false;
                    }
                }
            }
        }
    }

    if unreported_bytes > 0 {
        on_bytes(unreported_bytes);
    }

    let date_group = date_group_from_path(path);
    let worktree_owner_thread_id = resolve_worktree_owner_thread_id(cwd.as_deref());

    Some(CodexSessionInfo {
        id,
        path: path.to_string_lossy().to_string(),
        cwd,
        git_branch,
        originator,
        model,
        cli_version,
        thread_name,
        turn_count,
        start_time,
        end_time,
        total_tokens,
        is_ongoing,
        is_external_worker,
        is_inline_worker: false, // set by discover_sessions second pass
        parent_session_id: parent_thread_id, // resolved by discover_sessions second pass
        is_headless,
        is_archived,
        worker_nickname,
        worker_role,
        spawned_worker_ids,
        date_group,
        ai_title,
        approval_mode,
        history_base_thread_id,
        forked_from_thread_id,
        mentioned_thread_ids,
        worktree_owner_thread_id,
    })
}

/// The thread that owns `cwd`'s Codex-managed Git worktree checkout, if it is one.
///
/// `session_meta` carries no worktree field to read this from directly — confirmed against
/// the `codex` v0.156.1 binary's own `SessionConfiguredEvent` field list (`session_id`,
/// `forked_from_id`, `parent_thread_id`, `thread_source`, `model_provider_id`,
/// `permission_profile`; nothing else), the struct the rollout's `session_meta` line is
/// built from. Codex instead writes ownership into a `codex-thread.json` sidecar
/// (`struct OwnerRecord { version, ownerThreadId }`, per that same binary's
/// `worktree/src/paths.rs` strings) inside the worktree's own private git-dir. That git-dir
/// is found the same way plain `git` finds it for any linked worktree: `<cwd>/.git` is a
/// file (not a directory) whose content is `gitdir: <path>`.
fn resolve_worktree_owner_thread_id(cwd: Option<&str>) -> Option<String> {
    let worktree_dir = Path::new(cwd?);
    let git_file = worktree_dir.join(".git");
    if !git_file.is_file() {
        return None;
    }
    let pointer = fs::read_to_string(&git_file).ok()?;
    let git_dir = pointer.trim().strip_prefix("gitdir:")?.trim();
    // Git writes an absolute path by default, but `worktree.useRelativePaths` (Git 2.48+)
    // writes one relative to the worktree itself, the way git resolves it. Joining onto the
    // worktree dir covers both: `join` with an absolute path simply returns that path.
    let git_dir = worktree_dir.join(git_dir);
    let raw = fs::read_to_string(git_dir.join("codex-thread.json")).ok()?;
    let owner = parse_line_value(&raw)?;
    opt_str(&owner, "ownerThreadId")
}

/// The orchestrator that spawned this session, as the session itself records it.
///
/// Codex writes it twice on a subagent's `session_meta`: once at the top level, once
/// inside `source.subagent.thread_spawn`. Older subagent kinds (guardian review, memory
/// consolidation) only carry the top-level one, so both are read.
///
/// Codex v0.165.0 (PRs #56211, #56414, issue #363) defaults fresh profiles to the "memory
/// v2" pipeline and extends external-agent memory import to populate it. Checked against
/// the upstream `rust-v0.165.0` tag: `SubAgentSource::MemoryConsolidation` still serializes
/// to the plain string `"memory_consolidation"` under `source.subagent` (protocol.rs is
/// untouched by either PR), and v1/v2 selection only changes which directory backs
/// consolidation output — never the session's own `session_meta` shape. codex-trace never
/// reads that storage directory (`memories/` or `memories_v2/`) or the SQLite state DB
/// directly, so the v1/v2 split needs no parser change here.
fn parent_thread_id(payload: &Value) -> Option<String> {
    opt_str(payload, "parent_thread_id").or_else(|| {
        payload
            .get("source")
            .and_then(|source| source.get("subagent"))
            .and_then(|subagent| subagent.get("thread_spawn"))
            .and_then(|spawn| opt_str(spawn, "parent_thread_id"))
    })
}

fn worker_metadata(payload: &Value) -> (Option<String>, Option<String>) {
    let thread_spawn = payload
        .get("source")
        .and_then(|source| source.get("subagent"))
        .and_then(|subagent| subagent.get("thread_spawn"));

    let nickname = thread_spawn
        .and_then(|spawn| opt_str(spawn, "agent_nickname").or_else(|| opt_str(spawn, "nickname")));
    let role = thread_spawn
        .and_then(|spawn| opt_str(spawn, "agent_role").or_else(|| opt_str(spawn, "agent_type")));

    (nickname, role)
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn opt_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn output_text(payload: &Value) -> Option<String> {
    match payload.get("output") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(arr)) => Some(
            arr.iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    }
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn discover_sessions_reads_id_from_session_id_field() {
        // v0.129.0+ PR #20437: session_id field in session_meta payload
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/07");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-07T00-00-00-newsessid.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-07T00:00:00Z","type":"session_meta","payload":{"session_id":"new-sess-id","timestamp":"2026-05-07T00:00:00Z","cwd":"/tmp"}}"#,
                r#"{"timestamp":"2026-05-07T00:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-07T00:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746576002.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "new-sess-id").unwrap();
        assert_eq!(session.id, "new-sess-id");
    }

    #[test]
    fn discover_sessions_reads_id_from_thread_session_id() {
        // v0.129.0+ PR #21336: sessionId moved onto Thread object
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/07");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-07T00-01-00-threadsessid.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-07T00:01:00Z","type":"session_meta","payload":{"thread":{"sessionId":"thread-sess-id"},"timestamp":"2026-05-07T00:01:00Z","cwd":"/tmp"}}"#,
                r#"{"timestamp":"2026-05-07T00:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-07T00:01:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746576062.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "thread-sess-id").unwrap();
        assert_eq!(session.id, "thread-sess-id");
    }

    #[test]
    fn date_group_from_path_test() {
        let path = PathBuf::from("/home/user/.codex/sessions/2026/04/25/rollout-abc.jsonl");
        let dg = date_group_from_path(&path);
        assert_eq!(dg, "2026/04/25");
    }

    #[test]
    fn discover_sessions_collects_task_mention_thread_ids() {
        // Codex v0.150.0 (PRs #40308, #40315): a user_message carrying the TUI composer's
        // task-mention encoding should surface the referenced thread ID in
        // mentioned_thread_ids, distinct from spawn-based spawned_worker_ids.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-01T00-00-00-mentions.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-08-01T00:00:00Z","type":"session_meta","payload":{"id":"mentions-session","timestamp":"2026-08-01T00:00:00Z","cwd":"/tmp"}}"#,
                r#"{"timestamp":"2026-08-01T00:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-01T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Please check [@Review database migration](thread://abc123) before merging."}}"#,
                r#"{"timestamp":"2026-08-01T00:00:03Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1754006403.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "mentions-session")
            .unwrap();
        assert_eq!(session.mentioned_thread_ids, vec!["abc123".to_string()]);
        assert!(session.spawned_worker_ids.is_empty());
    }

    #[test]
    fn discover_sessions_links_sdk_spawn_agent_output() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/27");
        std::fs::create_dir_all(&day_dir).unwrap();

        let parent_path = day_dir.join("rollout-2026-04-27T16-50-45-019dcd46-parent.jsonl");
        std::fs::write(
            &parent_path,
            [
                r#"{"timestamp":"2026-04-27T04:50:45Z","type":"session_meta","payload":{"id":"parent","timestamp":"2026-04-27T04:50:45Z","source":"exec"}}"#,
                r#"{"timestamp":"2026-04-27T04:52:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-27T04:52:02Z","type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{\"agent_type\":\"worker\",\"message\":\"Collect evidence\"}","call_id":"call_spawn"}}"#,
                r#"{"timestamp":"2026-04-27T04:52:03Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_spawn","output":"{\"agent_id\":\"worker\",\"nickname\":\"Parfit\"}"}}"#,
                r#"{"timestamp":"2026-04-27T04:52:04Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1777279924.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let child_path = day_dir.join("rollout-2026-04-27T16-52-43-worker.jsonl");
        std::fs::write(
            &child_path,
            r#"{"timestamp":"2026-04-27T04:52:43Z","type":"session_meta","payload":{"id":"worker","timestamp":"2026-04-27T04:52:43Z","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent","depth":1,"agent_nickname":"Parfit","agent_role":"worker"}}}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let parent = sessions.iter().find(|s| s.id == "parent").unwrap();
        let child = sessions.iter().find(|s| s.id == "worker").unwrap();

        assert_eq!(parent.spawned_worker_ids, vec!["worker"]);
        assert!(child.is_external_worker);
        assert!(child.is_inline_worker);
        assert_eq!(child.parent_session_id.as_deref(), Some("parent"));
        assert_eq!(child.worker_nickname.as_deref(), Some("Parfit"));
        assert_eq!(child.worker_role.as_deref(), Some("worker"));
    }

    /// Two days of sessions, one file each, named so the walk order is checkable.
    fn sessions_over_two_days(tmp: &Path) {
        for (day, stamp) in [
            ("2026/09/17", "2026-09-17T09-00-00"),
            ("2026/09/18", "2026-09-18T09-00-00"),
        ] {
            let dir = tmp.join(day);
            std::fs::create_dir_all(&dir).unwrap();
            let id = day.replace('/', "-");
            std::fs::write(
                dir.join(format!("rollout-{stamp}-{id}.jsonl")),
                format!(
                    r#"{{"timestamp":"{stamp}Z","type":"session_meta","payload":{{"id":"{id}","timestamp":"2026-09-18T09:00:00Z","cwd":"/tmp"}}}}"#
                ),
            )
            .unwrap();
        }
    }

    #[test]
    fn a_walk_reaches_the_newest_day_first() {
        // The picker draws what has been read so far, so a walk that started with 2024
        // would leave a user staring at ancient sessions while today's were still coming.
        let tmp = tempdir().unwrap();
        sessions_over_two_days(tmp.path());

        let mut order: Vec<String> = Vec::new();
        discover_sessions_streaming(tmp.path(), |update| {
            if let Some(newest) = update.sessions.last() {
                if order.last() != Some(&newest.id) {
                    order.push(newest.id.clone());
                }
            }
            true
        })
        .unwrap();

        assert_eq!(order, vec!["2026-09-18", "2026-09-17"]);
    }

    #[test]
    fn a_walk_reports_each_file_as_it_reads_it() {
        let tmp = tempdir().unwrap();
        sessions_over_two_days(tmp.path());

        let mut files: Vec<usize> = Vec::new();
        let mut bytes: Vec<u64> = Vec::new();
        let sessions = discover_sessions_streaming(tmp.path(), |update| {
            files.push(update.files_read);
            bytes.push(update.bytes_read);
            true
        })
        .unwrap();

        assert_eq!(sessions.len(), 2);
        // Reports also arrive part-way through a file, so a file count can repeat; it
        // must never go backwards, and must end on every file read.
        assert!(files.windows(2).all(|w| w[0] <= w[1]), "{files:?}");
        assert_eq!(files.last(), Some(&2));
        assert!(bytes.windows(2).all(|w| w[0] <= w[1]), "{bytes:?}");
        assert!(bytes.last().is_some_and(|&b| b > 0));
    }

    #[test]
    fn a_walk_stops_when_asked_and_keeps_what_it_read() {
        // Changing the sessions directory supersedes a walk; it must not spend minutes
        // finishing one nobody is waiting for.
        let tmp = tempdir().unwrap();
        sessions_over_two_days(tmp.path());

        let sessions = discover_sessions_streaming(tmp.path(), |_| false).unwrap();

        assert_eq!(sessions.len(), 1, "stopped after the first file");
    }

    #[test]
    fn counting_files_matches_what_a_walk_reads() {
        let tmp = tempdir().unwrap();
        sessions_over_two_days(tmp.path());
        // Neither of these is a session file, so neither should be counted or read.
        std::fs::write(tmp.path().join("2026/09/18/notes.txt"), "x").unwrap();
        std::fs::write(tmp.path().join("2026/09/18/rollout-half.jsonl.tmp"), "x").unwrap();

        let (counted, bytes) = measure_session_files(tmp.path());
        let read = discover_sessions_streaming(tmp.path(), |_| true)
            .unwrap()
            .len();

        assert_eq!(counted, 2);
        assert_eq!(counted, read);
        assert!(
            bytes > 0,
            "the bar fills by bytes, so they have to be counted"
        );
    }

    #[test]
    fn a_compressed_session_is_counted_once_even_beside_its_plain_copy() {
        // Codex briefly keeps both while it materializes a rollout back for append. The
        // count has to agree with the walk or the progress bar never reaches the end.
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("2026/09/18");
        std::fs::create_dir_all(&dir).unwrap();
        let body = r#"{"timestamp":"2026-09-18T09:00:00Z","type":"session_meta","payload":{"id":"both","timestamp":"2026-09-18T09:00:00Z","cwd":"/tmp"}}"#;
        std::fs::write(dir.join("rollout-2026-09-18T09-00-00-both.jsonl"), body).unwrap();
        std::fs::write(dir.join("rollout-2026-09-18T09-00-00-both.jsonl.zst"), body).unwrap();

        assert_eq!(measure_session_files(tmp.path()).0, 1);
        assert_eq!(
            discover_sessions_streaming(tmp.path(), |_| true)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn discover_sessions_nests_a_multi_agent_v2_subagent_under_its_orchestrator() {
        // Codex v0.153.x: spawn_agent answers with a task path and no agent id, so the
        // orchestrator's own file never names the sessions it started. Without reading the
        // subagent's parent_thread_id these all sat beside the orchestrator in the sidebar.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/09/18");
        std::fs::create_dir_all(&day_dir).unwrap();

        let orchestrator_path = day_dir.join("rollout-2026-09-18T14-53-52-orchestrator.jsonl");
        std::fs::write(
            &orchestrator_path,
            [
                r#"{"timestamp":"2026-09-18T02:53:52Z","type":"session_meta","payload":{"id":"orchestrator","timestamp":"2026-09-18T02:53:52Z","source":"exec"}}"#,
                r#"{"timestamp":"2026-09-18T02:55:10Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-09-18T02:55:11Z","type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{\"task_name\":\"batch_1\"}","call_id":"call_spawn"}}"#,
                r#"{"timestamp":"2026-09-18T02:55:12Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_spawn","output":"{\"task_name\":\"/root/batch_1\"}"}}"#,
                r#"{"timestamp":"2026-09-18T02:55:13Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1789700113.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let subagent_path = day_dir.join("rollout-2026-09-18T14-55-13-subagent.jsonl");
        std::fs::write(
            &subagent_path,
            r#"{"timestamp":"2026-09-18T02:55:13Z","type":"session_meta","payload":{"id":"subagent","parent_thread_id":"orchestrator","timestamp":"2026-09-18T02:55:13Z","source":{"subagent":{"thread_spawn":{"parent_thread_id":"orchestrator","depth":1,"agent_nickname":"Mill","agent_role":null}}}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let orchestrator = sessions.iter().find(|s| s.id == "orchestrator").unwrap();
        let subagent = sessions.iter().find(|s| s.id == "subagent").unwrap();

        assert!(orchestrator.spawned_worker_ids.is_empty());
        assert!(orchestrator.parent_session_id.is_none());
        assert_eq!(subagent.parent_session_id.as_deref(), Some("orchestrator"));
        assert!(!subagent.is_inline_worker);
        assert!(subagent.is_external_worker);
    }

    #[test]
    fn discover_sessions_nests_a_guardian_review_under_the_session_it_reviews() {
        // Guardian review and memory-consolidation subagents carry no thread_spawn block,
        // only the top-level parent_thread_id.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/09/18");
        std::fs::create_dir_all(&day_dir).unwrap();

        std::fs::write(
            day_dir.join("rollout-2026-09-08T15-26-47-desktop.jsonl"),
            r#"{"timestamp":"2026-09-08T15:26:47Z","type":"session_meta","payload":{"id":"desktop","timestamp":"2026-09-08T15:26:47Z","cwd":"/tmp"}}"#,
        )
        .unwrap();
        std::fs::write(
            day_dir.join("rollout-2026-09-18T09-23-12-guardian.jsonl"),
            r#"{"timestamp":"2026-09-18T09:23:12Z","type":"session_meta","payload":{"id":"guardian","parent_thread_id":"desktop","timestamp":"2026-09-18T09:23:12Z","source":{"subagent":{"other":"guardian"}}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let guardian = sessions.iter().find(|s| s.id == "guardian").unwrap();

        assert_eq!(guardian.parent_session_id.as_deref(), Some("desktop"));
    }

    #[test]
    fn discover_sessions_nests_a_v0165_memory_consolidation_subagent_with_its_real_shape() {
        // Codex v0.165.0 (PRs #56211, #56414, issue #363): memory v2 became the default
        // pipeline for fresh profiles and external-agent memory import now feeds it too.
        // Verified against the upstream `rust-v0.165.0` tag that `SubAgentSource::MemoryConsolidation`
        // is a unit variant, so it serializes as the plain JSON string "memory_consolidation"
        // under `source.subagent` — never an object — regardless of which memory pipeline
        // version triggered the consolidation. This exercises that exact real-world shape
        // (prior coverage above only used the `{"other": "guardian"}` object shape).
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/09/18");
        std::fs::create_dir_all(&day_dir).unwrap();

        std::fs::write(
            day_dir.join("rollout-2026-09-08T15-26-47-desktop.jsonl"),
            r#"{"timestamp":"2026-09-08T15:26:47Z","type":"session_meta","payload":{"id":"desktop","timestamp":"2026-09-08T15:26:47Z","cwd":"/tmp"}}"#,
        )
        .unwrap();
        std::fs::write(
            day_dir.join("rollout-2026-09-18T09-23-12-consolidation.jsonl"),
            r#"{"timestamp":"2026-09-18T09:23:12Z","type":"session_meta","payload":{"id":"consolidation","parent_thread_id":"desktop","timestamp":"2026-09-18T09:23:12Z","source":{"subagent":"memory_consolidation"}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let consolidation = sessions.iter().find(|s| s.id == "consolidation").unwrap();

        assert_eq!(consolidation.parent_session_id.as_deref(), Some("desktop"));
        assert!(consolidation.is_external_worker);
        assert!(!consolidation.is_inline_worker);
    }

    #[test]
    fn a_session_cached_before_lineage_scanning_is_nested_without_re_reading_it() {
        // Upgrading must not force a re-read of every session file — that is minutes of
        // pegged CPU on a real sessions directory. The parent is on line one, so a cached
        // entry only needs its head read.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/09/18");
        std::fs::create_dir_all(&day_dir).unwrap();

        let orchestrator_path = day_dir.join("rollout-2026-09-18T14-53-52-orchestrator.jsonl");
        std::fs::write(
            &orchestrator_path,
            r#"{"timestamp":"2026-09-18T02:53:52Z","type":"session_meta","payload":{"id":"cached-orchestrator","timestamp":"2026-09-18T02:53:52Z","source":"exec"}}"#,
        )
        .unwrap();
        let subagent_path = day_dir.join("rollout-2026-09-18T14-55-13-subagent.jsonl");
        std::fs::write(
            &subagent_path,
            r#"{"timestamp":"2026-09-18T02:55:13Z","type":"session_meta","payload":{"id":"cached-subagent","parent_thread_id":"cached-orchestrator","timestamp":"2026-09-18T02:55:13Z","source":{"subagent":{"thread_spawn":{"parent_thread_id":"cached-orchestrator","depth":1,"agent_nickname":"Mill"}}}}}"#,
        )
        .unwrap();

        // A turn count no real scan of this file would produce, so the assertion below can
        // tell a cache hit from a rescan.
        let mut stale = scan_session_file(&subagent_path, &mut |_| {}).unwrap();
        stale.turn_count = 999;
        super::super::scan_cache::put(&subagent_path, &stale);
        super::super::scan_cache::forget_lineage(&subagent_path);

        let sessions = discover_sessions(tmp.path()).unwrap();
        let subagent = sessions.iter().find(|s| s.id == "cached-subagent").unwrap();

        assert_eq!(
            subagent.turn_count, 999,
            "served from the cache, not re-read"
        );
        assert_eq!(
            subagent.parent_session_id.as_deref(),
            Some("cached-orchestrator")
        );
    }

    /// Lays out a fake linked Git worktree at `worktree_dir`: a `.git` gitdir-pointer file
    /// plus the `codex-thread.json` sidecar it points to, exactly as Codex v0.156.0+ writes
    /// them for a real `--worktree`/`/worktree` checkout.
    fn write_fake_worktree(worktree_dir: &Path, git_dir: &Path, owner_thread_id: &str) {
        std::fs::create_dir_all(worktree_dir).unwrap();
        std::fs::create_dir_all(git_dir).unwrap();
        std::fs::write(
            worktree_dir.join(".git"),
            format!("gitdir: {}\n", git_dir.to_string_lossy()),
        )
        .unwrap();
        std::fs::write(
            git_dir.join("codex-thread.json"),
            format!(r#"{{"version":1,"ownerThreadId":"{owner_thread_id}"}}"#),
        )
        .unwrap();
    }

    #[test]
    fn resolve_worktree_owner_thread_id_reads_the_sidecar_through_the_gitdir_pointer() {
        let tmp = tempdir().unwrap();
        let worktree_dir = tmp.path().join("checkout");
        let git_dir = tmp.path().join("main-repo/.git/worktrees/checkout");
        write_fake_worktree(&worktree_dir, &git_dir, "owner-thread-abc");

        assert_eq!(
            resolve_worktree_owner_thread_id(Some(&worktree_dir.to_string_lossy())),
            Some("owner-thread-abc".to_string())
        );
    }

    #[test]
    fn resolve_worktree_owner_thread_id_follows_a_relative_gitdir_pointer() {
        // `worktree.useRelativePaths` (Git 2.48+) writes the pointer relative to the
        // worktree dir. It must resolve from there, not from the process's working dir.
        let tmp = tempdir().unwrap();
        let worktree_dir = tmp.path().join("checkout");
        let git_dir = tmp.path().join("main-repo/.git/worktrees/checkout");
        write_fake_worktree(&worktree_dir, &git_dir, "owner-thread-rel");
        std::fs::write(
            worktree_dir.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/checkout\n",
        )
        .unwrap();

        assert_eq!(
            resolve_worktree_owner_thread_id(Some(&worktree_dir.to_string_lossy())),
            Some("owner-thread-rel".to_string())
        );
    }

    #[test]
    fn resolve_worktree_owner_thread_id_is_none_for_a_plain_checkout() {
        let tmp = tempdir().unwrap();
        let plain_dir = tmp.path().join("plain-repo");
        std::fs::create_dir_all(plain_dir.join(".git")).unwrap();

        assert_eq!(
            resolve_worktree_owner_thread_id(Some(&plain_dir.to_string_lossy())),
            None,
            ".git is a directory here, not a worktree gitdir pointer"
        );
        assert_eq!(resolve_worktree_owner_thread_id(None), None);
    }

    #[test]
    fn discover_sessions_nests_a_worktree_session_under_its_owner_thread() {
        // Codex v0.156.0 (issue #302): a session run in a `--worktree`/`/worktree` checkout
        // has an unfamiliar `cwd` and no `parent_thread_id` in its own `session_meta` — the
        // owner link only exists in the worktree's `codex-thread.json` sidecar.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/09/18");
        std::fs::create_dir_all(&day_dir).unwrap();

        std::fs::write(
            day_dir.join("rollout-2026-09-18T09-00-00-owner.jsonl"),
            r#"{"timestamp":"2026-09-18T09:00:00Z","type":"session_meta","payload":{"id":"owner-thread","timestamp":"2026-09-18T09:00:00Z","cwd":"/main/repo"}}"#,
        )
        .unwrap();

        let worktree_dir = tmp.path().join("worktree-checkout");
        let git_dir = tmp
            .path()
            .join("main/repo/.git/worktrees/worktree-checkout");
        write_fake_worktree(&worktree_dir, &git_dir, "owner-thread");
        std::fs::write(
            day_dir.join("rollout-2026-09-18T09-05-00-worktree.jsonl"),
            format!(
                r#"{{"timestamp":"2026-09-18T09:05:00Z","type":"session_meta","payload":{{"id":"worktree-session","timestamp":"2026-09-18T09:05:00Z","cwd":"{}"}}}}"#,
                worktree_dir.to_string_lossy().replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let worktree_session = sessions
            .iter()
            .find(|s| s.id == "worktree-session")
            .unwrap();

        assert_eq!(
            worktree_session.worktree_owner_thread_id.as_deref(),
            Some("owner-thread")
        );
        assert_eq!(
            worktree_session.parent_session_id.as_deref(),
            Some("owner-thread"),
            "a worktree session should nest under the thread that owns its checkout"
        );
    }

    #[test]
    fn discover_sessions_groups_a_projectless_session_like_any_other() {
        // Codex v0.160.0 (issue #341): a "projectless" TUI session runs in a directory that
        // isn't a recognized Codex project (no saved trust decision, no root-marker match)
        // and has no Git repo at all — just an ordinary scratch folder. Its `session_meta`
        // line is shaped exactly like any other session's, since the upstream PR touches no
        // rollout/protocol file. It should be discovered and date_group'd the same as a
        // session anchored to a real project, with no worktree owner inferred from the lack
        // of a `.git`.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/10/25");
        std::fs::create_dir_all(&day_dir).unwrap();

        let scratch_dir = tmp.path().join("scratch-no-project");
        std::fs::create_dir_all(&scratch_dir).unwrap();

        std::fs::write(
            day_dir.join("rollout-2026-10-25T09-00-00-projectless.jsonl"),
            format!(
                r#"{{"timestamp":"2026-10-25T09:00:00Z","type":"session_meta","payload":{{"id":"projectless-session","timestamp":"2026-10-25T09:00:00Z","cwd":"{}"}}}}"#,
                scratch_dir.to_string_lossy().replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "projectless-session")
            .unwrap();

        assert_eq!(session.date_group, "2026/10/25");
        assert_eq!(
            session.cwd.as_deref(),
            Some(scratch_dir.to_string_lossy()).as_deref()
        );
        assert_eq!(session.worktree_owner_thread_id, None);
        assert_eq!(session.parent_session_id, None);
    }

    #[test]
    fn discover_sessions_handles_untrusted_exec_run_like_any_other() {
        // Codex v0.169.0 (issue #389): a `codex exec` run in a directory with no saved
        // trust decision keeps project configuration and MCP servers disabled unless
        // `--trust` is passed, even with `--sandbox workspace-write`. The upstream PR
        // touches no rollout/protocol file, so such a session's `session_meta` line is
        // shaped exactly like any other — it should be discovered and date_group'd the
        // same way, with no special handling for the absence of MCP activity.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/11/13");
        std::fs::create_dir_all(&day_dir).unwrap();
        std::fs::write(
            day_dir.join("rollout-2026-11-13T09-00-00-untrusted-exec.jsonl"),
            [
                r#"{"timestamp":"2026-11-13T09:00:00Z","type":"session_meta","payload":{"id":"untrusted-exec-session","timestamp":"2026-11-13T09:00:00Z","cwd":"/untrusted/project","cli_version":"0.169.0","originator":"codex_exec"}}"#,
                r#"{"timestamp":"2026-11-13T09:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-11-13T09:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1794726002.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "untrusted-exec-session")
            .expect("an untrusted-directory exec session must discover like any other");

        assert_eq!(session.date_group, "2026/11/13");
        assert_eq!(session.originator.as_deref(), Some("codex_exec"));
        assert!(
            !session.is_headless,
            "codex_exec is not remote-control; must not be flagged headless"
        );
        assert_eq!(session.turn_count, 1);
    }

    #[test]
    fn discover_sessions_leaves_a_subagent_at_the_top_level_when_its_parent_is_missing() {
        // The orchestrator's rollout can be deleted, archived elsewhere, or simply live
        // outside the directory being scanned. An unresolvable parent must not hide the row.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/09/18");
        std::fs::create_dir_all(&day_dir).unwrap();
        std::fs::write(
            day_dir.join("rollout-2026-09-18T14-55-13-subagent.jsonl"),
            r#"{"timestamp":"2026-09-18T02:55:13Z","type":"session_meta","payload":{"id":"subagent","parent_thread_id":"gone","timestamp":"2026-09-18T02:55:13Z","source":{"subagent":{"thread_spawn":{"parent_thread_id":"gone","depth":1,"agent_nickname":"Mill"}}}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let subagent = sessions.iter().find(|s| s.id == "subagent").unwrap();

        assert!(subagent.parent_session_id.is_none());
        assert_eq!(
            page_of(sessions, None, 0, None, IndexProgress::default()).groups[0].count,
            1
        );
    }

    #[test]
    fn discover_sessions_links_collab_spawn_end_event() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/16");
        std::fs::create_dir_all(&day_dir).unwrap();

        let parent_path = day_dir.join("rollout-2026-04-16T11-38-08-019d9382-parent.jsonl");
        std::fs::write(
            &parent_path,
            [
                r#"{"timestamp":"2026-04-16T11:38:08Z","type":"session_meta","payload":{"id":"parent","timestamp":"2026-04-16T11:38:08Z","source":"cli"}}"#,
                r#"{"timestamp":"2026-04-16T11:48:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-16T11:48:02Z","type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{\"agent_type\":\"worker\",\"message\":\"Collect graph\"}","call_id":"call_spawn"}}"#,
                r#"{"timestamp":"2026-04-16T11:48:03Z","type":"event_msg","payload":{"type":"collab_agent_spawn_end","call_id":"call_spawn","sender_thread_id":"parent","new_thread_id":"worker","new_agent_nickname":"Noether","new_agent_role":"worker","prompt":"Collect graph","status":"pending_init"}}"#,
                r#"{"timestamp":"2026-04-16T11:48:04Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_spawn","output":"{\"agent_id\":\"worker\",\"nickname\":\"Noether\"}"}}"#,
                r#"{"timestamp":"2026-04-16T11:48:05Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1776335285.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let child_path = day_dir.join("rollout-2026-04-16T11-48-09-worker.jsonl");
        std::fs::write(
            &child_path,
            r#"{"timestamp":"2026-04-16T11:48:09Z","type":"session_meta","payload":{"id":"worker","timestamp":"2026-04-16T11:48:09Z","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent","depth":1,"agent_nickname":"Noether","agent_role":"worker"}}}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let parent = sessions.iter().find(|s| s.id == "parent").unwrap();
        let child = sessions.iter().find(|s| s.id == "worker").unwrap();

        assert_eq!(parent.spawned_worker_ids, vec!["worker"]);
        assert!(child.is_external_worker);
        assert!(child.is_inline_worker);
        assert_eq!(child.worker_nickname.as_deref(), Some("Noether"));
        assert_eq!(child.worker_role.as_deref(), Some("worker"));
    }

    #[test]
    fn discover_sessions_marks_later_started_turn_ongoing_after_completed_turn() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/27");
        std::fs::create_dir_all(&day_dir).unwrap();

        let session_path = day_dir.join("rollout-2026-04-27T17-10-00-active.jsonl");
        std::fs::write(
            &session_path,
            [
                r#"{"timestamp":"2026-04-27T05:10:00Z","type":"session_meta","payload":{"id":"active","timestamp":"2026-04-27T05:10:00Z","source":"cli"}}"#,
                r#"{"timestamp":"2026-04-27T05:10:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-27T05:10:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1777281002.0}}"#,
                r#"{"timestamp":"2026-04-27T05:10:03Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "active").unwrap();

        assert_eq!(session.turn_count, 2);
        assert!(session.is_ongoing);
        assert_eq!(session.end_time, None);
    }

    #[test]
    fn discover_sessions_marks_completed_latest_turn_not_ongoing() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/27");
        std::fs::create_dir_all(&day_dir).unwrap();

        let session_path = day_dir.join("rollout-2026-04-27T17-20-00-complete.jsonl");
        std::fs::write(
            &session_path,
            [
                r#"{"timestamp":"2026-04-27T05:20:00Z","type":"session_meta","payload":{"id":"complete","timestamp":"2026-04-27T05:20:00Z","source":"cli"}}"#,
                r#"{"timestamp":"2026-04-27T05:20:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-27T05:20:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1777281602.0}}"#,
                r#"{"timestamp":"2026-04-27T05:20:03Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}"#,
                r#"{"timestamp":"2026-04-27T05:20:04Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-2","completed_at":1777281604.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "complete").unwrap();

        assert_eq!(session.turn_count, 2);
        assert!(!session.is_ongoing);
        assert!(session.end_time.is_some());
    }

    #[test]
    fn discover_sessions_reads_ai_title() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/30");
        std::fs::create_dir_all(&day_dir).unwrap();

        let session_path = day_dir.join("rollout-2026-04-30T10-00-00-aititle.jsonl");
        std::fs::write(
            &session_path,
            [
                r#"{"timestamp":"2026-04-30T10:00:00Z","type":"session_meta","payload":{"id":"aititle-session","timestamp":"2026-04-30T10:00:00Z","ai-title":"Refactor the auth module"}}"#,
                r#"{"timestamp":"2026-04-30T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-30T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746007202.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "aititle-session").unwrap();
        assert_eq!(
            session.ai_title.as_deref(),
            Some("Refactor the auth module")
        );
    }

    #[test]
    fn discover_sessions_session_end_marks_not_ongoing() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/30");
        std::fs::create_dir_all(&day_dir).unwrap();

        let session_path = day_dir.join("rollout-2026-04-30T10-01-00-ended.jsonl");
        std::fs::write(
            &session_path,
            [
                r#"{"timestamp":"2026-04-30T10:01:00Z","type":"session_meta","payload":{"id":"ended-session","timestamp":"2026-04-30T10:01:00Z"}}"#,
                r#"{"timestamp":"2026-04-30T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-30T10:01:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746007262.0}}"#,
                r#"{"timestamp":"2026-04-30T10:01:03Z","type":"session_end","payload":{}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "ended-session").unwrap();
        assert!(!session.is_ongoing);
    }

    #[test]
    fn discover_sessions_session_end_overrides_ongoing_turn() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/30");
        std::fs::create_dir_all(&day_dir).unwrap();

        let session_path = day_dir.join("rollout-2026-04-30T10-02-00-endmarker.jsonl");
        std::fs::write(
            &session_path,
            [
                r#"{"timestamp":"2026-04-30T10:02:00Z","type":"session_meta","payload":{"id":"endmarker-session","timestamp":"2026-04-30T10:02:00Z"}}"#,
                r#"{"timestamp":"2026-04-30T10:02:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-30T10:02:02Z","type":"session_end","payload":{}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "endmarker-session")
            .unwrap();
        assert!(!session.is_ongoing);
    }

    // Codex v0.130.0 (PR #21424): `codex remote-control` starts headless app-server sessions.
    // Sessions initiated this way carry originator == "remote-control" in session_meta.

    #[test]
    fn discover_sessions_detects_remote_control_via_originator() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/08");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-08T10-00-00-headless.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-08T10:00:00Z","type":"session_meta","payload":{"id":"headless-session","timestamp":"2026-05-08T10:00:00Z","originator":"remote-control","cli_version":"0.130.0"}}"#,
                r#"{"timestamp":"2026-05-08T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-08T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746698402.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "headless-session")
            .unwrap();
        assert!(
            session.is_headless,
            "originator:remote-control must set is_headless"
        );
        assert!(!session.is_external_worker);
    }

    #[test]
    fn discover_sessions_detects_remote_control_via_source_string() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/08");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-08T10-01-00-headless2.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-08T10:01:00Z","type":"session_meta","payload":{"id":"headless-session-2","timestamp":"2026-05-08T10:01:00Z","source":"remote-control","cli_version":"0.130.0"}}"#,
                r#"{"timestamp":"2026-05-08T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-08T10:01:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746698462.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "headless-session-2")
            .unwrap();
        assert!(
            session.is_headless,
            "source:remote-control must set is_headless"
        );
    }

    #[test]
    fn discover_sessions_regular_session_is_not_headless() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/08");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-08T10-02-00-regular.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-08T10:02:00Z","type":"session_meta","payload":{"id":"regular-session","timestamp":"2026-05-08T10:02:00Z","source":"exec","cli_version":"0.130.0"}}"#,
                r#"{"timestamp":"2026-05-08T10:02:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-08T10:02:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746698522.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "regular-session").unwrap();
        assert!(!session.is_headless, "exec session must not be headless");
    }

    #[test]
    fn discover_sessions_subagent_source_is_not_headless() {
        // source.subagent (object) must not be confused with source == "remote-control" (string).
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/08");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-08T10-03-00-subagent.jsonl");
        std::fs::write(
            &path,
            r#"{"timestamp":"2026-05-08T10:03:00Z","type":"session_meta","payload":{"id":"subagent-session","timestamp":"2026-05-08T10:03:00Z","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent","depth":1}}}}}"#,
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "subagent-session")
            .unwrap();
        assert!(!session.is_headless, "subagent source must not be headless");
        assert!(
            session.is_external_worker,
            "subagent source must be external_worker"
        );
    }

    #[test]
    fn reads_total_tokens_from_task_complete_v0128() {
        // Codex v0.128.0 adds prompt_tokens/completion_tokens/total_tokens to task_complete.
        // The discover scanner should use these as a fallback when no token_count event exists.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/04/30");
        std::fs::create_dir_all(&day_dir).unwrap();
        let session_path = day_dir.join("rollout-2026-04-30T10-00-00-s1.jsonl");
        std::fs::write(
            &session_path,
            [
                r#"{"timestamp":"2026-04-30T10:00:00Z","type":"session_meta","payload":{"id":"s1","timestamp":"2026-04-30T10:00:00Z"}}"#,
                r#"{"timestamp":"2026-04-30T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-04-30T10:00:10Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1746007210.0,"prompt_tokens":1500,"completion_tokens":300,"total_tokens":1800}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "s1").unwrap();

        assert_eq!(session.total_tokens, Some(1800));
    }

    // Codex v0.131.0 (PR #22268): collab_agent_spawn_end event renamed new_thread_id → new_session_id.
    // Verify the discover scanner reads new_session_id when new_thread_id is absent.
    #[test]
    fn discover_sessions_links_collab_spawn_end_event_v0131_new_session_id() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/18");
        std::fs::create_dir_all(&day_dir).unwrap();

        let parent_path = day_dir.join("rollout-2026-05-18T10-00-00-parent-v131.jsonl");
        std::fs::write(
            &parent_path,
            [
                r#"{"timestamp":"2026-05-18T10:00:00Z","type":"session_meta","payload":{"id":"parent-v131","timestamp":"2026-05-18T10:00:00Z","cli_version":"0.131.0","source":"cli"}}"#,
                r#"{"timestamp":"2026-05-18T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-18T10:00:02Z","type":"response_item","payload":{"type":"function_call","name":"spawn_agent","arguments":"{\"agent_type\":\"worker\",\"message\":\"Gather data\"}","call_id":"call_spawn_v131"}}"#,
                r#"{"timestamp":"2026-05-18T10:00:03Z","type":"event_msg","payload":{"type":"collab_agent_spawn_end","call_id":"call_spawn_v131","sender_session_id":"parent-v131","new_session_id":"worker-v131","new_agent_nickname":"Hypatia","new_agent_role":"worker","prompt":"Gather data","status":"pending_init"}}"#,
                r#"{"timestamp":"2026-05-18T10:00:04Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_spawn_v131","output":"{\"agent_id\":\"worker-v131\",\"nickname\":\"Hypatia\"}"}}"#,
                r#"{"timestamp":"2026-05-18T10:00:05Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1747562405.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let child_path = day_dir.join("rollout-2026-05-18T10-00-09-worker-v131.jsonl");
        std::fs::write(
            &child_path,
            r#"{"timestamp":"2026-05-18T10:00:09Z","type":"session_meta","payload":{"id":"worker-v131","timestamp":"2026-05-18T10:00:09Z","cli_version":"0.131.0","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent-v131","depth":1,"agent_nickname":"Hypatia","agent_role":"worker"}}}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let parent = sessions.iter().find(|s| s.id == "parent-v131").unwrap();
        let child = sessions.iter().find(|s| s.id == "worker-v131").unwrap();

        assert_eq!(parent.spawned_worker_ids, vec!["worker-v131"]);
        assert!(child.is_external_worker);
        assert!(child.is_inline_worker);
        assert_eq!(child.worker_nickname.as_deref(), Some("Hypatia"));
        assert_eq!(child.worker_role.as_deref(), Some("worker"));
    }

    // Codex v0.131.0 (PRs #22594, #22647, #22724): profile-v2 layered config format.
    //
    // codex-trace reads only JSONL session files — never Codex TOML config files. The
    // profile-v2 changes affect what appears in session_meta: a `profile` field may name
    // the active profile; `instructions_file` is gone from config so instructions arrive
    // via `base_instructions.text` or are absent entirely. The discover scanner must handle
    // both cases without panicking.
    //
    // Note: As of Codex v0.134.0 (PRs #23883, #24051, #24055, #24059), --profile-v2 was
    // renamed to --profile and all legacy profile v1 support was removed. See the v0134_*
    // tests below for the corresponding v0.134.0 verification.

    #[test]
    fn discover_sessions_v0131_profile_v2_session_discovered_correctly() {
        // session_meta with profile-v2 `profile` field (--profile-v2 renamed to --profile
        // in v0.134.0): discover scanner must not panic and must populate cli_version
        // correctly from the payload.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/18");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-18T10-00-00-profilev2.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-18T10:00:00Z","type":"session_meta","payload":{"id":"v0131-disc-profile","timestamp":"2026-05-18T10:00:00Z","cwd":"/home/user","cli_version":"0.131.0","model_provider":"openai","profile":"work","base_instructions":{"text":"You are helpful."}}}"#,
                r#"{"timestamp":"2026-05-18T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-18T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1747562402.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0131-disc-profile")
            .unwrap();
        assert_eq!(session.cli_version.as_deref(), Some("0.131.0"));
        assert_eq!(session.turn_count, 1);
        assert!(!session.is_ongoing);
    }

    #[test]
    fn discover_sessions_v0131_no_instructions_discovered_correctly() {
        // sessions from v0.131.0 without instructions (instructions_file removed) must be
        // discovered and indexed normally — the absent field has no effect on discovery.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/18");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-18T10-01-00-noinstr.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-18T10:01:00Z","type":"session_meta","payload":{"id":"v0131-disc-noinstr","timestamp":"2026-05-18T10:01:00Z","cwd":"/home/user","cli_version":"0.131.0","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-05-18T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-18T10:01:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1747562462.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0131-disc-noinstr")
            .unwrap();
        assert_eq!(session.cli_version.as_deref(), Some("0.131.0"));
        assert_eq!(session.turn_count, 1);
        assert!(!session.is_ongoing);
    }

    // Codex v0.134.0 (PRs #23883, #24051, #24055, #24059): --profile-v2 renamed to --profile;
    // legacy profile v1 support removed entirely.
    //
    // codex-trace reads JSONL session files only — it never invokes `codex` or reads Codex
    // TOML config. Sessions from v0.134.0+ carry the same `profile` field in session_meta
    // as v0.131.0+ sessions. The discover scanner is unaffected; these tests confirm
    // v0.134.0 sessions are discovered and indexed correctly.

    #[test]
    fn discover_sessions_v0134_profile_session_discovered_correctly() {
        // session_meta with --profile active (flag renamed from --profile-v2 in v0.134.0):
        // discover scanner must not panic and must populate cli_version correctly.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/26");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-26T10-00-00-profile.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-26T10:00:00Z","type":"session_meta","payload":{"id":"v0134-disc-profile","timestamp":"2026-05-26T10:00:00Z","cwd":"/home/user","cli_version":"0.134.0","model_provider":"openai","profile":"work","base_instructions":{"text":"You are helpful."}}}"#,
                r#"{"timestamp":"2026-05-26T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-26T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1748254802.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0134-disc-profile")
            .unwrap();
        assert_eq!(session.cli_version.as_deref(), Some("0.134.0"));
        assert_eq!(session.turn_count, 1);
        assert!(!session.is_ongoing);
    }

    #[test]
    fn discover_sessions_v0134_no_profile_discovered_correctly() {
        // v0.134.0 session without --profile: no `profile` field in session_meta.
        // The discover scanner must index the session normally — the absent field has no
        // effect on discovery (legacy profile v1 removal is transparent to codex-trace).
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/05/26");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-05-26T10-01-00-noprofile.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-05-26T10:01:00Z","type":"session_meta","payload":{"id":"v0134-disc-noprofile","timestamp":"2026-05-26T10:01:00Z","cwd":"/home/user","cli_version":"0.134.0","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-05-26T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-05-26T10:01:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1748254862.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0134-disc-noprofile")
            .unwrap();
        assert_eq!(session.cli_version.as_deref(), Some("0.134.0"));
        assert_eq!(session.turn_count, 1);
        assert!(!session.is_ongoing);
    }

    // Codex v0.137.0 (PRs #25089, #25087): cold session rollout files are now stored
    // compressed with zstd. discover_sessions must detect and decompress them transparently.

    fn compress_zstd(data: &[u8]) -> Vec<u8> {
        zstd::encode_all(data, 3).expect("zstd compress failed")
    }

    #[test]
    fn discover_sessions_v0137_zstd_compressed_session() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/04");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-04T10-00-00-zstd.jsonl");
        let content = [
            r#"{"timestamp":"2026-06-04T10:00:00Z","type":"session_meta","payload":{"id":"v0137-disc-zstd","timestamp":"2026-06-04T10:00:00Z","cwd":"/project","cli_version":"0.137.0","model_provider":"openai"}}"#,
            r#"{"timestamp":"2026-06-04T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
            r#"{"timestamp":"2026-06-04T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1748995202.0}}"#,
        ]
        .join("\n");
        std::fs::write(&path, compress_zstd(content.as_bytes())).unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions.iter().find(|s| s.id == "v0137-disc-zstd").unwrap();
        assert_eq!(session.cli_version.as_deref(), Some("0.137.0"));
        assert_eq!(session.turn_count, 1);
        assert!(!session.is_ongoing);
    }

    // Codex v0.136.0: sessions can be archived via `codex archive`. The JSONL gains
    // a session_archived top-level entry; `codex unarchive` appends session_unarchived.
    // discover_sessions must expose is_archived correctly in all cases.

    #[test]
    fn discover_sessions_v0136_session_archived_event_sets_is_archived() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-01T10-00-00-archived.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-06-01T10:00:00Z","type":"session_meta","payload":{"id":"archived-session","timestamp":"2026-06-01T10:00:00Z","cwd":"/project","cli_version":"0.136.0"}}"#,
                r#"{"timestamp":"2026-06-01T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-06-01T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1748772002.0}}"#,
                r#"{"timestamp":"2026-06-01T10:00:03Z","type":"session_archived"}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "archived-session")
            .unwrap();
        assert!(
            session.is_archived,
            "session_archived event must set is_archived"
        );
        assert!(!session.is_ongoing);
    }

    #[test]
    fn discover_sessions_v0136_session_unarchived_clears_is_archived() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-01T10-01-00-unarchived.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-06-01T10:01:00Z","type":"session_meta","payload":{"id":"unarchived-session","timestamp":"2026-06-01T10:01:00Z","cwd":"/project","cli_version":"0.136.0"}}"#,
                r#"{"timestamp":"2026-06-01T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-06-01T10:01:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1748772062.0}}"#,
                r#"{"timestamp":"2026-06-01T10:01:03Z","type":"session_archived"}"#,
                r#"{"timestamp":"2026-06-01T10:01:04Z","type":"session_unarchived"}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "unarchived-session")
            .unwrap();
        assert!(
            !session.is_archived,
            "session_unarchived event must clear is_archived"
        );
    }

    #[test]
    fn discover_sessions_v0136_archived_flag_in_session_meta_payload() {
        // session_meta.archived = true covers the case where the meta is written with the
        // archived flag already set (e.g. a session archived in a previous codex run).
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-01T10-02-00-metaarchived.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-06-01T10:02:00Z","type":"session_meta","payload":{"id":"meta-archived-session","timestamp":"2026-06-01T10:02:00Z","cwd":"/project","cli_version":"0.136.0","archived":true}}"#,
                r#"{"timestamp":"2026-06-01T10:02:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-06-01T10:02:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1748772122.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "meta-archived-session")
            .unwrap();
        assert!(
            session.is_archived,
            "archived:true in session_meta payload must set is_archived"
        );
    }

    #[test]
    fn discover_sessions_v0136_regular_session_is_not_archived() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-01T10-03-00-notarchived.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-06-01T10:03:00Z","type":"session_meta","payload":{"id":"not-archived-session","timestamp":"2026-06-01T10:03:00Z","cwd":"/project","cli_version":"0.136.0"}}"#,
                r#"{"timestamp":"2026-06-01T10:03:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-06-01T10:03:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1748772182.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "not-archived-session")
            .unwrap();
        assert!(
            !session.is_archived,
            "session without archive events must not be archived"
        );
    }

    #[test]
    fn discover_sessions_v0137_plain_and_compressed_coexist() {
        // Mixed directory: some plain, some compressed — both must be discovered correctly.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/04");
        std::fs::create_dir_all(&day_dir).unwrap();

        let plain_path = day_dir.join("rollout-2026-06-04T09-00-00-plain.jsonl");
        std::fs::write(
            &plain_path,
            [
                r#"{"timestamp":"2026-06-04T09:00:00Z","type":"session_meta","payload":{"id":"v0136-plain","timestamp":"2026-06-04T09:00:00Z","cli_version":"0.136.0"}}"#,
                r#"{"timestamp":"2026-06-04T09:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
                r#"{"timestamp":"2026-06-04T09:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t1","completed_at":1748991602.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let compressed_path = day_dir.join("rollout-2026-06-04T10-00-00-compressed.jsonl");
        let compressed_content = [
            r#"{"timestamp":"2026-06-04T10:00:00Z","type":"session_meta","payload":{"id":"v0137-compressed","timestamp":"2026-06-04T10:00:00Z","cli_version":"0.137.0"}}"#,
            r#"{"timestamp":"2026-06-04T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
            r#"{"timestamp":"2026-06-04T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t1","completed_at":1748995202.0}}"#,
        ]
        .join("\n");
        std::fs::write(
            &compressed_path,
            compress_zstd(compressed_content.as_bytes()),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        assert!(
            sessions.iter().any(|s| s.id == "v0136-plain"),
            "plain session must be found"
        );
        assert!(
            sessions.iter().any(|s| s.id == "v0137-compressed"),
            "compressed session must be found"
        );
    }

    // Issue #209 / Codex v0.146.0 (PR #34566 touches rollout compression cleanup):
    // Codex's background compression worker (codex-rs/rollout/src/compression.rs) replaces a
    // cold `rollout-*.jsonl` file with a `rollout-*.jsonl.zst` sibling and removes the plain
    // file — it does not rewrite zstd bytes into the original `.jsonl` name. discover_sessions
    // must recognize the `.jsonl.zst` suffix so a compressed session isn't silently dropped.

    #[test]
    fn discover_sessions_v0146_compressed_only_session_uses_real_zst_suffix() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/07/28");
        std::fs::create_dir_all(&day_dir).unwrap();

        // Real Codex compression appends `.zst` to the plain filename rather than
        // compressing in place under the original `.jsonl` name.
        let compressed_path = day_dir.join("rollout-2026-07-28T10-00-00-coldsession.jsonl.zst");
        let content = [
            r#"{"timestamp":"2026-07-28T10:00:00Z","type":"session_meta","payload":{"id":"v0146-cold","timestamp":"2026-07-28T10:00:00Z","cli_version":"0.146.0"}}"#,
            r#"{"timestamp":"2026-07-28T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
            r#"{"timestamp":"2026-07-28T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t1","completed_at":1753696802.0}}"#,
        ]
        .join("\n");
        std::fs::write(&compressed_path, compress_zstd(content.as_bytes())).unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        assert!(
            sessions.iter().any(|s| s.id == "v0146-cold"),
            "session compressed to a `.jsonl.zst` sibling must still be discovered, not silently dropped"
        );
    }

    #[test]
    fn discover_sessions_v0146_compressed_sibling_of_existing_plain_not_double_counted() {
        // Codex briefly materializes a compressed rollout back to plain `.jsonl` for append
        // before removing the `.zst` copy. If both are momentarily present, the session must
        // be counted once, not twice.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/07/28");
        std::fs::create_dir_all(&day_dir).unwrap();

        let base_name = "rollout-2026-07-28T11-00-00-transition.jsonl";
        let content = [
            r#"{"timestamp":"2026-07-28T11:00:00Z","type":"session_meta","payload":{"id":"v0146-transition","timestamp":"2026-07-28T11:00:00Z","cli_version":"0.146.0"}}"#,
            r#"{"timestamp":"2026-07-28T11:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
            r#"{"timestamp":"2026-07-28T11:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t1","completed_at":1753700402.0}}"#,
        ]
        .join("\n");

        std::fs::write(day_dir.join(base_name), &content).unwrap();
        std::fs::write(
            day_dir.join(format!("{base_name}.zst")),
            compress_zstd(content.as_bytes()),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let matches: Vec<_> = sessions
            .iter()
            .filter(|s| s.id == "v0146-transition")
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "plain + compressed copies of the same rollout must be counted once, not twice"
        );
    }

    // Codex v0.142.0 (PR #29432, PR #29457): persistent log verbosity reduced.
    //
    // PR #29432: Responses WebSocket events are no longer logged on every message.
    // PR #29457: Noisy/duplicated telemetry targets are filtered from persistent logs.
    //
    // codex-trace reads session data from JSONL rollout files at ~/.codex/sessions/ — it does
    // not read persistent log files or WebSocket streams. Session reconstruction relies on
    // task_started/task_complete turn boundaries, response_item entries, and turn_context; none
    // of these depend on the per-WebSocket-message events or telemetry entries that v0.142.0
    // stops writing. discover_sessions must work correctly even when the event stream is sparser.

    #[test]
    fn discover_sessions_v0142_sparse_session_discovered_correctly() {
        // v0.142.0 session: no per-WebSocket-message event_msg entries (PR #29432 stops
        // writing them). Session reconstruction works purely from task_started, response_item,
        // and task_complete. discover_sessions must populate all fields correctly.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/22");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-22T10-00-00-v0142.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-06-22T10:00:00Z","type":"session_meta","payload":{"id":"v0142-disc-session","timestamp":"2026-06-22T10:00:00Z","cwd":"/project","cli_version":"0.142.0","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-06-22T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-06-22T10:00:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":"Hello"}}"#,
                r#"{"timestamp":"2026-06-22T10:00:03Z","type":"turn_context","payload":{"model":"gpt-5","cwd":"/project"}}"#,
                r#"{"timestamp":"2026-06-22T10:00:04Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1782122404.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0142-disc-session")
            .expect("v0.142.0 session must be discovered");
        assert_eq!(session.cli_version.as_deref(), Some("0.142.0"));
        assert_eq!(session.cwd.as_deref(), Some("/project"));
        assert_eq!(session.turn_count, 1);
        assert!(!session.is_ongoing, "completed session must not be ongoing");
    }

    #[test]
    fn discover_sessions_v0142_responses_ws_events_in_old_format_do_not_corrupt_discovery() {
        // Pre-v0.142.0 sessions may contain per-WebSocket-message event_msg entries
        // (response.output_item.added, response.done, etc.) that v0.142.0 no longer writes.
        // discover_sessions must index these sessions correctly — unknown event_msg payload
        // types are ignored by the scanner's match arms, leaving turn_count intact.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/22");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-22T10-01-00-v0142-ws.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-06-22T10:01:00Z","type":"session_meta","payload":{"id":"v0142-ws-disc","timestamp":"2026-06-22T10:01:00Z","cwd":"/project","cli_version":"0.142.0"}}"#,
                r#"{"timestamp":"2026-06-22T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                // WebSocket streaming events that v0.142.0 no longer logs — must be harmlessly skipped
                r#"{"timestamp":"2026-06-22T10:01:02Z","type":"event_msg","payload":{"type":"response.output_item.added","item":{"type":"message"}}}"#,
                r#"{"timestamp":"2026-06-22T10:01:03Z","type":"event_msg","payload":{"type":"response.done","response_id":"resp-1","status":"completed"}}"#,
                // Telemetry entry that v0.142.0 filters (PR #29457) — must also be skipped
                r#"{"timestamp":"2026-06-22T10:01:04Z","type":"event_msg","payload":{"type":"telemetry_flush","target":"metrics","batch_size":7}}"#,
                r#"{"timestamp":"2026-06-22T10:01:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":"Done"}}"#,
                r#"{"timestamp":"2026-06-22T10:01:06Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1782122466.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0142-ws-disc")
            .expect("session with WebSocket events must be discoverable");
        assert_eq!(session.cli_version.as_deref(), Some("0.142.0"));
        assert_eq!(
            session.turn_count, 1,
            "WebSocket events must not inflate turn_count"
        );
        assert!(!session.is_ongoing);
    }

    #[test]
    fn v0140_discover_sessions_with_secret_auth_storage_configuration_in_session_meta() {
        // Codex v0.140.0 (PRs #27504, #27535, #27539, #27541): CLI auth and MCP OAuth
        // credentials are now stored in an encrypted secret namespace. The new config option
        // `secret_auth_storage_configuration` controls the storage backend. If this value
        // ever appears in session_meta, discover_sessions must handle it without errors —
        // the loosely-typed Value parser ignores all fields it does not explicitly consume.
        // codex-trace never reads credential files; it only reads JSONL session files.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/06/15");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-06-15T10-00-00-v0140.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-06-15T10:00:00Z","type":"session_meta","payload":{"id":"v0140-disc-session","timestamp":"2026-06-15T10:00:00Z","cwd":"/project","cli_version":"0.140.0","model_provider":"openai","secret_auth_storage_configuration":"keychain","mcp_oauth_storage":"encrypted"}}"#,
                r#"{"timestamp":"2026-06-15T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-06-15T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1749988802.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0140-disc-session")
            .expect("v0.140.0 session must be discovered");
        assert_eq!(session.cli_version.as_deref(), Some("0.140.0"));
        assert_eq!(session.cwd.as_deref(), Some("/project"));
        assert!(!session.is_ongoing, "completed session must not be ongoing");
    }

    #[test]
    fn v0143_token_budget_abort_marks_session_not_ongoing() {
        // Codex v0.142.0 introduced `token_budget_abort`; v0.143.0 (PRs #29918, #30144)
        // reliably flushes it to disk during shutdown. discover_sessions must recognise
        // this event as a turn-terminating signal so the session is NOT shown as ongoing.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/07/12");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-07-12T10-00-00-v0143-budget.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-07-12T10:00:00Z","type":"session_meta","payload":{"id":"v0143-budget-disc","timestamp":"2026-07-12T10:00:00Z","cwd":"/project","cli_version":"0.143.0","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-07-12T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-07-12T10:00:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":"Working..."}}"#,
                r#"{"timestamp":"2026-07-12T10:00:03Z","type":"event_msg","payload":{"type":"token_budget_abort","turn_id":"turn-1","limit":8000,"used":8001}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0143-budget-disc")
            .expect("session terminated by token_budget_abort must be discovered");
        assert_eq!(session.cli_version.as_deref(), Some("0.143.0"));
        assert!(
            !session.is_ongoing,
            "token_budget_abort must mark session as not ongoing"
        );
        assert_eq!(
            session.end_time.as_deref(),
            Some("2026-07-12T10:00:03Z"),
            "end_time must be set from token_budget_abort timestamp"
        );
    }

    #[test]
    fn v0143_inference_stream_cancelled_marks_session_not_ongoing() {
        // Codex v0.143.0 (PRs #29918, #30144) reliably preserves `inference_stream_cancelled`
        // events on disk during shutdown. discover_sessions must recognise this event as a
        // turn-terminating signal so the session is NOT shown as ongoing.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/07/12");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-07-12T10-01-00-v0143-cancel.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-07-12T10:01:00Z","type":"session_meta","payload":{"id":"v0143-cancel-disc","timestamp":"2026-07-12T10:01:00Z","cwd":"/project","cli_version":"0.143.0","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-07-12T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-07-12T10:01:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":"Working..."}}"#,
                r#"{"timestamp":"2026-07-12T10:01:03Z","type":"event_msg","payload":{"type":"inference_stream_cancelled","turn_id":"turn-1","reason":"user_interrupt"}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0143-cancel-disc")
            .expect("session terminated by inference_stream_cancelled must be discovered");
        assert_eq!(session.cli_version.as_deref(), Some("0.143.0"));
        assert!(
            !session.is_ongoing,
            "inference_stream_cancelled must mark session as not ongoing"
        );
        assert_eq!(
            session.end_time.as_deref(),
            Some("2026-07-12T10:01:03Z"),
            "end_time must be set from inference_stream_cancelled timestamp"
        );
    }

    // Codex v0.163.0 (PR openai/codex#53451): incomplete model responses now terminate the
    // turn immediately as a non-retryable `ResponseIncomplete` error instead of a generic,
    // retryable stream error. There is no dedicated wire event for this — it is delivered
    // as the existing generic `error` event_msg, which discover_sessions previously fell
    // through to its catch-all arm without ending the scan's `is_ongoing` state.

    #[test]
    fn v0163_response_incomplete_error_marks_session_not_ongoing() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/10/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-10-01T10-00-00-v0163-incomplete.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":"v0163-incomplete-disc","timestamp":"2026-10-01T10:00:00Z","cwd":"/project","cli_version":"0.163.0","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-10-01T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-10-01T10:00:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":"Working..."}}"#,
                r#"{"timestamp":"2026-10-01T10:00:03Z","type":"event_msg","payload":{"type":"error","message":"Incomplete response returned, reason: max_output_tokens"}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0163-incomplete-disc")
            .expect("session terminated by a response-incomplete error must be discovered");
        assert_eq!(session.cli_version.as_deref(), Some("0.163.0"));
        assert!(
            !session.is_ongoing,
            "a terminal error event must mark session as not ongoing"
        );
        assert_eq!(
            session.end_time.as_deref(),
            Some("2026-10-01T10:00:03Z"),
            "end_time must be set from the error event's timestamp"
        );
    }

    // Codex v0.146.0 (PRs #34621, #35220, issue #210): paginated threads that fork or
    // inherit history from another rollout carry session_meta.history_base.thread_id,
    // pointing at the source rollout this one continues from. discover_sessions must
    // surface this so a paginated-history continuation is not treated as a fully
    // independent session with no prior context.

    #[test]
    fn discover_sessions_v0146_reads_history_base_thread_id() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-01T10-00-00-v0146-fork.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-08-01T10:00:00Z","type":"session_meta","payload":{"id":"v0146-fork-child","timestamp":"2026-08-01T10:00:00Z","cwd":"/project","cli_version":"0.146.0","model_provider":"openai","history_mode":"paginated","history_base":{"thread_id":"v0146-fork-parent","end_ordinal_exclusive":5,"end_byte_offset":512}}}"#,
                r#"{"timestamp":"2026-08-01T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-01T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1785657602.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0146-fork-child")
            .expect("paginated fork continuation must be discovered");
        assert_eq!(
            session.history_base_thread_id.as_deref(),
            Some("v0146-fork-parent"),
            "history_base.thread_id must be surfaced as history_base_thread_id"
        );
    }

    #[test]
    fn discover_sessions_v0146_no_history_base_is_none() {
        // Legacy-history sessions (and paginated sessions with no inherited prefix) must
        // not set history_base_thread_id.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-01T10-01-00-v0146-nofork.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-08-01T10:01:00Z","type":"session_meta","payload":{"id":"v0146-nofork","timestamp":"2026-08-01T10:01:00Z","cwd":"/project","cli_version":"0.146.0","model_provider":"openai","history_mode":"legacy"}}"#,
                r#"{"timestamp":"2026-08-01T10:01:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-01T10:01:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1785657662.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0146-nofork")
            .expect("session must be discovered");
        assert!(
            session.history_base_thread_id.is_none(),
            "session without history_base must have history_base_thread_id == None"
        );
    }

    #[test]
    fn discover_sessions_v0146_malformed_history_base_does_not_panic() {
        // Defensive: a history_base object missing thread_id must be tolerated, not panic.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/01");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-01T10-02-00-v0146-malformed.jsonl");
        std::fs::write(
            &path,
            r#"{"timestamp":"2026-08-01T10:02:00Z","type":"session_meta","payload":{"id":"v0146-malformed","timestamp":"2026-08-01T10:02:00Z","history_mode":"paginated","history_base":{"end_ordinal_exclusive":5}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0146-malformed")
            .expect("session must be discovered even with malformed history_base");
        assert!(session.history_base_thread_id.is_none());
    }

    // Codex v0.147.0 (issue #220): persistent thread sections (PRs #35722/#36007/#36380)
    // are SQLite-only and never reach the rollout JSONL, and incremental transcript
    // browsing (PRs #36948/#36950) is TUI rendering built on the existing v0.146.0
    // pagination protocol. These tests lock in that a v0.147.0 session still discovers
    // and parses correctly, and that the v0.146.0 pagination marker keeps working
    // unaffected by either change.

    #[test]
    fn discover_sessions_v0147_session_parses_normally() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/10");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-10T09-00-00-v0147-basic.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-08-10T09:00:00Z","type":"session_meta","payload":{"id":"v0147-basic","timestamp":"2026-08-10T09:00:00Z","cwd":"/project","cli_version":"0.147.0","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-08-10T09:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-10T09:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1786435202.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0147-basic")
            .expect("v0.147.0 session must be discovered");
        assert_eq!(session.cli_version.as_deref(), Some("0.147.0"));
    }

    #[test]
    fn discover_sessions_v0147_history_base_thread_id_still_works() {
        // Regression: the TUI-side incremental transcript browsing added in v0.147.0
        // (PRs #36948/#36950) must not disturb the v0.146.0 pagination lineage marker.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/10");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-10T09-01-00-v0147-fork.jsonl");
        std::fs::write(
            &path,
            r#"{"timestamp":"2026-08-10T09:01:00Z","type":"session_meta","payload":{"id":"v0147-fork-child","timestamp":"2026-08-10T09:01:00Z","cli_version":"0.147.0","history_mode":"paginated","history_base":{"thread_id":"v0147-fork-parent","end_ordinal_exclusive":8,"end_byte_offset":1024}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0147-fork-child")
            .expect("v0.147.0 paginated fork continuation must be discovered");
        assert_eq!(
            session.history_base_thread_id.as_deref(),
            Some("v0147-fork-parent")
        );
    }

    #[test]
    fn discover_sessions_v0147_unrecognized_section_field_does_not_panic() {
        // Defensive: even if a future Codex patch release ever mirrored SQLite section
        // metadata into the rollout file, an unrecognized `section` object on session_meta
        // must be tolerated (ignored), not panic — this scanner reads fields by name via
        // serde_json::Value and has no code path that looks at `section` at all.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/10");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-10T09-02-00-v0147-section.jsonl");
        std::fs::write(
            &path,
            r#"{"timestamp":"2026-08-10T09:02:00Z","type":"session_meta","payload":{"id":"v0147-section","timestamp":"2026-08-10T09:02:00Z","cli_version":"0.147.0","section":{"id":"pinned","name":"Pinned"}}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0147-section")
            .expect("session must be discovered even with an unrecognized section field");
        assert_eq!(session.cli_version.as_deref(), Some("0.147.0"));
    }

    // Codex v0.148.0/v0.149.0 (PRs #37367, #38819, issue #238): `codex exec fork` and
    // `codex exec resume` populate the app-server's SessionConfiguredEvent.forked_from_id
    // (previously hardcoded to None in codex-rs/exec/src/lib.rs). That value is persisted
    // verbatim into the rollout's session_meta.forked_from_id field by
    // codex-rs/rollout/src/recorder.rs for any forked or fork-descended thread — this is a
    // distinct, session-level signal from the per-turn task_started.forked_from_thread_id
    // field. discover_sessions must surface it so fork lineage from `codex exec fork` is
    // detected even when no per-turn signal is present.

    #[test]
    fn discover_sessions_v0148_reads_forked_from_id_for_exec_fork() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/20");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-20T10-00-00-v0148-exec-fork.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-08-20T10:00:00Z","type":"session_meta","payload":{"id":"v0148-exec-fork-child","timestamp":"2026-08-20T10:00:00Z","cwd":"/project","cli_version":"0.148.0","model_provider":"openai","originator":"codex_exec","forked_from_id":"v0148-exec-fork-parent"}}"#,
                r#"{"timestamp":"2026-08-20T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-20T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1787306402.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0148-exec-fork-child")
            .expect("codex exec fork session must be discovered");
        assert_eq!(
            session.forked_from_thread_id.as_deref(),
            Some("v0148-exec-fork-parent"),
            "session_meta.forked_from_id must be surfaced as forked_from_thread_id even with \
             no task_started.forked_from_thread_id present"
        );
    }

    #[test]
    fn discover_sessions_no_forked_from_id_is_none() {
        // Non-forked sessions (the vast majority) must not set forked_from_thread_id.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/20");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-20T10-01-00-v0148-nofork.jsonl");
        std::fs::write(
            &path,
            r#"{"timestamp":"2026-08-20T10:01:00Z","type":"session_meta","payload":{"id":"v0148-nofork","timestamp":"2026-08-20T10:01:00Z","cwd":"/project","cli_version":"0.148.0","model_provider":"openai"}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0148-nofork")
            .expect("session must be discovered");
        assert!(
            session.forked_from_thread_id.is_none(),
            "session without forked_from_id must have forked_from_thread_id == None"
        );
    }

    #[test]
    fn discover_sessions_empty_forked_from_id_is_none() {
        // Defensive: an empty-string forked_from_id must be treated as absent, not surfaced
        // as a bogus lineage pointer.
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/20");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-08-20T10-02-00-v0148-empty-fork.jsonl");
        std::fs::write(
            &path,
            r#"{"timestamp":"2026-08-20T10:02:00Z","type":"session_meta","payload":{"id":"v0148-empty-fork","timestamp":"2026-08-20T10:02:00Z","cli_version":"0.148.0","forked_from_id":""}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0148-empty-fork")
            .expect("session must be discovered even with an empty forked_from_id");
        assert!(session.forked_from_thread_id.is_none());
    }

    // Codex v0.169.0 (PRs #59784, #60152, #60181, issue #391): a saved ("Attached") TUI
    // side-chat tab is recorded as an ordinary rollout file — see the note above
    // `discover_sessions` for how this was confirmed against the upstream source. Its
    // session_meta carries the new `attached_thread`/`thread_source` fields alongside the
    // pre-existing `forked_from_id`; this must parse cleanly, surface the fork lineage the
    // same way `codex exec fork` already does, and not be mistaken for a subagent or
    // headless session.
    #[test]
    fn discover_sessions_v0169_attached_side_chat_is_discovered_like_any_other_session() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/11/13");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-11-13T10-00-00-v0169-side-chat.jsonl");
        std::fs::write(
            &path,
            r#"{"timestamp":"2026-11-13T10:00:00Z","type":"session_meta","payload":{"id":"v0169-side-chat-child","timestamp":"2026-11-13T10:00:00Z","cwd":"/project","cli_version":"0.169.0","originator":"vscode","model_provider":"openai","forked_from_id":"v0169-side-chat-parent","attached_thread":true,"thread_source":"tui_side_chat"}}"#,
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0169-side-chat-child")
            .expect("saved side-chat session must be discovered like any other rollout file");
        assert_eq!(
            session.forked_from_thread_id.as_deref(),
            Some("v0169-side-chat-parent"),
            "forked_from_id must still be surfaced as forked_from_thread_id for a side chat"
        );
        assert!(
            !session.is_external_worker,
            "a side chat is not a system-spawned subagent"
        );
        assert!(
            !session.is_headless,
            "a side chat is not a remote-control session"
        );
        assert!(
            session.parent_session_id.is_none(),
            "a side chat is not nested under its parent — nesting is driven by \
             parent_thread_id/spawned_worker_ids, which a fork never sets"
        );
    }

    // Codex v0.171.0 (issue #411): thread/session listing grew a SQLite-backed "state
    // database" fast path for the app-server's own listing, search, and analytics RPCs
    // (PRs #61727, #61730, #61866, #61928, #61955, #62138) — see the note above
    // `discover_sessions` for how this was confirmed against the upstream source. None of
    // those PRs touch the rollout writer or change what lands in `session_meta`, so a
    // v0.171.0 session's rollout file is shaped exactly like any earlier version's and
    // must be discovered the same way, with no dependency on any database query.
    #[test]
    fn discover_sessions_v0171_state_database_session_discovers_like_any_other() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/11/20");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join("rollout-2026-11-20T09-00-00-v0171-state-db.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-11-20T09:00:00Z","type":"session_meta","payload":{"id":"v0171-state-db-session","timestamp":"2026-11-20T09:00:00Z","cwd":"/project","cli_version":"0.171.0","originator":"codex_cli_rs","model_provider":"openai"}}"#,
                r#"{"timestamp":"2026-11-20T09:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-11-20T09:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1795244402.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0171-state-db-session")
            .expect("a v0.171.0 session must still be discovered by scanning sessions_dir alone");

        assert_eq!(session.date_group, "2026/11/20");
        assert_eq!(session.turn_count, 1);
        assert!(
            !session.is_headless,
            "an ordinary codex_cli_rs session must not be flagged headless"
        );
        assert!(
            session.parent_session_id.is_none(),
            "a standalone session has no parent regardless of any state-database linkage"
        );
    }

    // Codex v0.149.0 (PR #39385): the TUI's queue-by-name command resolution now picks
    // the most recently active session when multiple sessions share a queue name,
    // instead of erroring on the ambiguity. codex-trace never resolves sessions by
    // name — discovery reads one CodexSessionInfo per rollout file, identified solely
    // by the `id` extracted from session_meta. `thread_name` (from `thread_name_updated`)
    // is stored only as a display label and is never used to look up, merge, or
    // deduplicate sessions. Verify two independent session files sharing the same
    // thread_name are still discovered as two fully separate sessions, each keeping
    // its own id — there is no name-based resolution path here for the upstream
    // TUI behavior change to affect.
    #[test]
    fn v0149_duplicate_thread_name_sessions_remain_independent() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/20");
        std::fs::create_dir_all(&day_dir).unwrap();

        let older_path = day_dir.join("rollout-2026-08-20T09-00-00-v0149-older.jsonl");
        std::fs::write(
            &older_path,
            [
                r#"{"timestamp":"2026-08-20T09:00:00Z","type":"session_meta","payload":{"id":"v0149-older","timestamp":"2026-08-20T09:00:00Z","cwd":"/project","cli_version":"0.149.0"}}"#,
                r#"{"timestamp":"2026-08-20T09:00:01Z","type":"event_msg","payload":{"type":"thread_name_updated","thread_name":"shared-queue-name"}}"#,
                r#"{"timestamp":"2026-08-20T09:00:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-20T09:00:03Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1755680403.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let newer_path = day_dir.join("rollout-2026-08-20T10-00-00-v0149-newer.jsonl");
        std::fs::write(
            &newer_path,
            [
                r#"{"timestamp":"2026-08-20T10:00:00Z","type":"session_meta","payload":{"id":"v0149-newer","timestamp":"2026-08-20T10:00:00Z","cwd":"/project","cli_version":"0.149.0"}}"#,
                r#"{"timestamp":"2026-08-20T10:00:01Z","type":"event_msg","payload":{"type":"thread_name_updated","thread_name":"shared-queue-name"}}"#,
                r#"{"timestamp":"2026-08-20T10:00:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-20T10:00:03Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1755684003.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        assert_eq!(sessions.len(), 2);

        let older = sessions.iter().find(|s| s.id == "v0149-older").unwrap();
        let newer = sessions.iter().find(|s| s.id == "v0149-newer").unwrap();
        assert_eq!(older.thread_name.as_deref(), Some("shared-queue-name"));
        assert_eq!(newer.thread_name.as_deref(), Some("shared-queue-name"));
    }

    // Codex v0.149.0 (PR #39034): queued messages written by another process can now
    // be dispatched into a session's rollout file. Whichever session's file receives
    // the dispatched message, codex-trace still discovers/attributes it correctly:
    // discovery is driven purely by the file's own on-disk content (id, turns, thread
    // name), not by which process authored a given line. Simulate a queued message
    // landing as an additional turn appended to an already-active session's rollout
    // and verify it is folded into that same session, not lost or misattributed.
    #[test]
    fn v0149_queued_message_appended_to_existing_session_is_attributed_correctly() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/20");
        std::fs::create_dir_all(&day_dir).unwrap();

        let path = day_dir.join("rollout-2026-08-20T11-00-00-v0149-target.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-08-20T11:00:00Z","type":"session_meta","payload":{"id":"v0149-target","timestamp":"2026-08-20T11:00:00Z","cwd":"/project","cli_version":"0.149.0"}}"#,
                r#"{"timestamp":"2026-08-20T11:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-20T11:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1755687602.0}}"#,
                // Message queued by another process, dispatched once this session picked it up.
                r#"{"timestamp":"2026-08-20T11:05:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}"#,
                r#"{"timestamp":"2026-08-20T11:05:01Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-2","completed_at":1755687901.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        assert_eq!(sessions.len(), 1);
        let session = sessions
            .iter()
            .find(|s| s.id == "v0149-target")
            .expect("queued-into session must still be discovered by its own id");
        assert_eq!(session.turn_count, 2);
        assert!(!session.is_ongoing);
    }

    // Codex v0.166.0 (PRs #57232, #57273, issue #362): `codex queue` gained a
    // `--resume` flag that resumes an unloaded thread immediately after queueing a
    // message into it, and now rejects unsupported options instead of silently
    // accepting them. codex-trace never invokes `codex queue` itself (no script,
    // fixture, or doc in this repo shells out to it), and the stricter option
    // validation is a CLI argument-parsing change with no on-disk effect. The only
    // thing codex-trace could be affected by is the shape of the rollout file a
    // resumed-after-queue thread produces, which is indistinguishable from the
    // queue-then-dispatch case already covered by
    // `v0149_queued_message_appended_to_existing_session_is_attributed_correctly`:
    // the resumed thread simply appends another turn to its existing session file.
    // Verify that still holds.
    #[test]
    fn v0166_queue_resume_appends_turn_to_existing_session_like_any_resume() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/08/20");
        std::fs::create_dir_all(&day_dir).unwrap();

        let path = day_dir.join("rollout-2026-08-20T12-00-00-v0166-target.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-08-20T12:00:00Z","type":"session_meta","payload":{"id":"v0166-target","timestamp":"2026-08-20T12:00:00Z","cwd":"/project","cli_version":"0.166.0"}}"#,
                r#"{"timestamp":"2026-08-20T12:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-08-20T12:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1755691202.0}}"#,
                // `codex queue --resume` queues a message into the idle thread above and
                // immediately resumes it, which appends a new turn just like any other resume.
                r#"{"timestamp":"2026-08-20T12:10:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}"#,
                r#"{"timestamp":"2026-08-20T12:10:01Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-2","completed_at":1755691801.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        assert_eq!(sessions.len(), 1);
        let session = sessions
            .iter()
            .find(|s| s.id == "v0166-target")
            .expect("queue --resume session must still be discovered by its own id");
        assert_eq!(session.turn_count, 2);
        assert!(!session.is_ongoing);
    }

    // Codex v0.175.0 (PRs #65173, #65586, issue #433): removed the legacy `codex cloud`
    // and `codex apply` commands, pointing users at `codex exec --cloud` for
    // non-interactive Cloud runs instead. codex-trace never invokes `codex`, `codex cloud`,
    // or `codex apply` itself (no script, fixture, or doc in this repo shells out to any of
    // them), so there is no special-case handling keyed to their removed output to retire.
    // `codex exec --cloud` is a new flag on the already-supported `codex exec` subcommand,
    // not a new rollout shape: it still writes `session_meta.source: "exec"`, already
    // covered by `discover_sessions_regular_session_is_not_headless`. Verify that still
    // holds for a `--cloud` run.
    #[test]
    fn v0175_exec_cloud_run_is_a_regular_exec_session() {
        let tmp = tempdir().unwrap();
        let day_dir = tmp.path().join("2026/12/09");
        std::fs::create_dir_all(&day_dir).unwrap();

        let path = day_dir.join("rollout-2026-12-09T10-00-00-v0175-cloud.jsonl");
        std::fs::write(
            &path,
            [
                r#"{"timestamp":"2026-12-09T10:00:00Z","type":"session_meta","payload":{"id":"v0175-cloud","timestamp":"2026-12-09T10:00:00Z","cwd":"/project","source":"exec","cli_version":"0.175.0"}}"#,
                r#"{"timestamp":"2026-12-09T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
                r#"{"timestamp":"2026-12-09T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1796810402.0}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let sessions = discover_sessions(tmp.path()).unwrap();
        let session = sessions
            .iter()
            .find(|s| s.id == "v0175-cloud")
            .expect("codex exec --cloud session must still be discovered by its own id");
        assert!(
            !session.is_headless,
            "codex exec --cloud is still source:\"exec\", not remote-control"
        );
        assert_eq!(session.turn_count, 1);
        assert!(!session.is_ongoing);
    }

    /// Write a one-turn session and return its path.
    fn write_one_turn_session(dir: &Path, id: &str) -> PathBuf {
        let day_dir = dir.join("2026/09/16");
        std::fs::create_dir_all(&day_dir).unwrap();
        let path = day_dir.join(format!("rollout-2026-09-16T10-00-00-{id}.jsonl"));
        std::fs::write(
            &path,
            [
                format!(
                    r#"{{"timestamp":"2026-09-16T10:00:00Z","type":"session_meta","payload":{{"id":"{id}","timestamp":"2026-09-16T10:00:00Z","cwd":"/project"}}}}"#
                ),
                r#"{"timestamp":"2026-09-16T10:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#.to_string(),
                r#"{"timestamp":"2026-09-16T10:00:02Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1789552802.0}}"#.to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        path
    }

    #[test]
    fn discovery_serves_an_unchanged_file_from_the_scan_cache() {
        let tmp = tempdir().unwrap();
        let path = write_one_turn_session(tmp.path(), "cached-hit");

        assert_eq!(discover_sessions(tmp.path()).unwrap()[0].turn_count, 1);

        // Plant a turn count the file itself could never produce. Getting it
        // back proves the second walk answered without reopening the file.
        let mut planted = discover_sessions(tmp.path()).unwrap()[0].clone();
        planted.turn_count = 99;
        super::super::scan_cache::put(&path, &planted);

        assert_eq!(discover_sessions(tmp.path()).unwrap()[0].turn_count, 99);
    }

    #[test]
    fn discovery_rescans_a_file_that_has_grown() {
        let tmp = tempdir().unwrap();
        let path = write_one_turn_session(tmp.path(), "cached-miss");
        discover_sessions(tmp.path()).unwrap();

        let mut grown = std::fs::read_to_string(&path).unwrap();
        grown.push_str(
            "\n{\"timestamp\":\"2026-09-16T10:00:03Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-2\"}}",
        );
        grown.push_str(
            "\n{\"timestamp\":\"2026-09-16T10:00:04Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-2\",\"completed_at\":1789552804.0}}",
        );
        std::fs::write(&path, grown).unwrap();

        assert_eq!(discover_sessions(tmp.path()).unwrap()[0].turn_count, 2);
    }

    #[test]
    fn discovery_forgets_a_session_that_has_been_deleted() {
        let tmp = tempdir().unwrap();
        let path = write_one_turn_session(tmp.path(), "cached-gone");
        assert_eq!(discover_sessions(tmp.path()).unwrap().len(), 1);

        std::fs::remove_file(&path).unwrap();

        assert!(discover_sessions(tmp.path()).unwrap().is_empty());
        assert!(super::super::scan_cache::get(&path).is_none());
    }

    fn info(id: &str, date_group: &str) -> CodexSessionInfo {
        CodexSessionInfo {
            id: id.to_string(),
            path: format!("/sessions/{date_group}/rollout-{id}.jsonl"),
            date_group: date_group.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_page_returns_only_the_batch_that_was_asked_for() {
        let all: Vec<CodexSessionInfo> = (0..10)
            .map(|i| info(&i.to_string(), "2026/09/16"))
            .collect();

        let page = page_of(all, None, 4, Some(3), IndexProgress::default());

        assert_eq!(
            page.sessions
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["4", "5", "6"]
        );
    }

    #[test]
    fn a_page_reports_how_many_sessions_there_are_in_total() {
        let all: Vec<CodexSessionInfo> = (0..10)
            .map(|i| info(&i.to_string(), "2026/09/16"))
            .collect();

        // Without this the list has no way to know whether to ask for more.
        assert_eq!(
            page_of(all, None, 0, Some(3), IndexProgress::default()).total,
            10
        );
    }

    #[test]
    fn asking_past_the_end_yields_an_empty_page_rather_than_an_error() {
        let all: Vec<CodexSessionInfo> =
            (0..3).map(|i| info(&i.to_string(), "2026/09/16")).collect();

        let page = page_of(all, None, 99, Some(10), IndexProgress::default());

        assert!(page.sessions.is_empty());
        assert_eq!(page.total, 3);
    }

    #[test]
    fn no_limit_returns_everything_from_the_offset() {
        let all: Vec<CodexSessionInfo> =
            (0..5).map(|i| info(&i.to_string(), "2026/09/16")).collect();

        assert_eq!(
            page_of(all, None, 2, None, IndexProgress::default())
                .sessions
                .len(),
            3
        );
    }

    #[test]
    fn a_search_runs_over_every_session_not_just_the_first_batch() {
        let mut all: Vec<CodexSessionInfo> = (0..50)
            .map(|i| info(&i.to_string(), "2026/09/16"))
            .collect();
        all[40].thread_name = Some("the needle".to_string());

        // The UI only ever holds a batch at a time, so a search that looked at what was
        // already fetched would never find this one.
        let page = page_of(all, Some("needle"), 0, Some(10), IndexProgress::default());

        assert_eq!(page.total, 1);
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].id, "40");
    }

    #[test]
    fn a_search_matches_the_name_the_id_and_the_working_directory() {
        let mut named = info("a", "2026/09/16");
        named.thread_name = Some("Refactor the parser".to_string());
        let mut located = info("b", "2026/09/16");
        located.cwd = Some("/Users/dev/projects/widget".to_string());
        let by_id = info("c-unique-id", "2026/09/16");
        let all = vec![named, located, by_id];

        assert_eq!(
            page_of(
                all.clone(),
                Some("refactor"),
                0,
                None,
                IndexProgress::default()
            )
            .total,
            1
        );
        assert_eq!(
            page_of(
                all.clone(),
                Some("WIDGET"),
                0,
                None,
                IndexProgress::default()
            )
            .total,
            1
        );
        assert_eq!(
            page_of(all, Some("c-unique"), 0, None, IndexProgress::default()).total,
            1
        );
    }

    #[test]
    fn a_blank_search_is_the_same_as_no_search() {
        let all: Vec<CodexSessionInfo> =
            (0..4).map(|i| info(&i.to_string(), "2026/09/16")).collect();

        assert_eq!(
            page_of(all, Some("   "), 0, None, IndexProgress::default()).total,
            4
        );
    }

    #[test]
    fn group_counts_cover_the_whole_list_not_the_batch() {
        let mut all: Vec<CodexSessionInfo> =
            (0..8).map(|i| info(&i.to_string(), "2026/09/16")).collect();
        all.extend((8..11).map(|i| info(&i.to_string(), "2026/09/15")));

        // The sidebar shows these on its date headers, so a count of what happens to be
        // loaded would read far too low until the user scrolled to the bottom.
        let page = page_of(all, None, 0, Some(2), IndexProgress::default());

        assert_eq!(
            page.groups,
            vec![
                DateGroupCount {
                    date_group: "2026/09/16".to_string(),
                    count: 8
                },
                DateGroupCount {
                    date_group: "2026/09/15".to_string(),
                    count: 3
                },
            ]
        );
    }

    #[test]
    fn group_counts_leave_out_sessions_drawn_under_a_parent() {
        let mut all = vec![info("parent", "2026/09/16"), info("worker", "2026/09/16")];
        all[1].is_inline_worker = true;
        all[1].parent_session_id = Some("parent".to_string());

        // The tree draws a spawned session under its parent, not as a row of its own.
        assert_eq!(
            page_of(all, None, 0, None, IndexProgress::default()).groups[0].count,
            1
        );
    }

    #[test]
    fn a_session_with_no_date_is_grouped_as_unknown() {
        let all = vec![info("a", "")];

        assert_eq!(
            page_of(all, None, 0, None, IndexProgress::default()).groups[0].date_group,
            "unknown"
        );
    }

    #[test]
    fn a_date_that_turns_up_again_further_down_lands_in_the_same_group() {
        let all = vec![
            info("a", "2026/09/16"),
            info("b", "2026/09/15"),
            info("c", "2026/09/16"),
        ];

        // The tree groups through a Map, so it would merge these; the counts have to agree.
        let page = page_of(all, None, 0, None, IndexProgress::default());
        assert_eq!(page.groups.len(), 2);
        assert_eq!(page.groups[0].count, 2);
    }
}
