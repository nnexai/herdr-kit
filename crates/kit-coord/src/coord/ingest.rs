//! Ingesting a remote delegate's reports from its host outbox into the
//! journal, exactly once: an entry is journaled with its host sequence, which
//! the fold keeps as `remote_seq`, and only then acknowledged on the host.
//!
//! An entry is validated against the task's immutable binding, so reports
//! filed before the agent was lost or replaced still arrive. A problem that
//! can never go away (shape, kind, incarnation, size) becomes one durable
//! `task.remote_rejected`, so it never blocks the entries after it; a
//! transport failure acknowledges nothing and the entry stays for later.
use std::fs::File;
use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs2::FileExt;
use kit_core::paths::{SymlinkMessage, no_links, write_atomic};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::artifacts::{self, Source, ensure_dir_private};
use super::host::{MAX_FIELD, MAX_NOTE, MAX_SUMMARY, encoded_len};
use super::ids::TaskId;
use super::journal::{EntryTooLarge, Journal};
use super::kinds::{Actor, AttachmentMode, AttachmentRef, Kind, Outcome, RemoteSeq};
use super::paths::CoordPaths;
use super::remote::{self, Host, HostIncarnation, MAX_CHUNK};
use super::state::TaskState;

const MAX_RESULT: u64 = 1024 * 1024;

/// The origin's per-task drain lock: the watcher's drains and a closing
/// command never ingest the same task at once.
pub struct DrainLock(#[allow(dead_code)] File);
pub fn drain_lock(paths: &CoordPaths, task: &TaskId, wait: Duration) -> Result<DrainLock> {
    paths.ensure()?;
    let dir = paths.dir.join("remote-drain");
    ensure_dir_private(&dir)?;
    let path = dir.join(format!("{}.lock", task.as_str()));
    no_links(&path, SymlinkMessage::WithPath)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(DrainLock(file)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => {
                return Err(super::error::not_ready(
                    "task_busy",
                    format!("{} is being drained: {e}", task.as_str()),
                ));
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct Drained {
    entries: Vec<serde_json::Value>,
    #[serde(default)]
    more: bool,
}
#[derive(Debug, Deserialize)]
struct Blob {
    size: u64,
    sha256: String,
    data_b64: String,
    eof: bool,
}
#[derive(Debug, Deserialize)]
struct Item {
    size: u64,
    sha256: String,
}
#[derive(Debug, Deserialize)]
struct Attachment {
    index: usize,
    label: String,
    mode: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}
#[derive(Debug, Deserialize)]
struct Entry {
    seq: u64,
    kind: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    text: Option<String>,
    incarnation: HostIncarnation,
    #[serde(default)]
    result: Option<Item>,
    #[serde(default)]
    attachments: Vec<Attachment>,
}

/// What an entry turned out to be once fetched. Only a structural problem
/// rejects an entry; a failed result or attachment transfer keeps the report
/// without it.
enum Fetched {
    Valid {
        entry: Entry,
        result: Option<Vec<u8>>,
        files: tempfile::TempDir,
        /// Why the result was dropped.
        result_failed: Option<String>,
        /// Staged attachments that could not be transferred, by entry index.
        failed: std::collections::BTreeMap<usize, String>,
    },
    Rejected {
        seq: u64,
        reason: String,
    },
}

/// Fetch one blob in chunks and check its size and digest. `Ok(Err)` means
/// the blob is invalid or gone from the host for good; `Err` means the host
/// could not be read and the entry stays for a later drain.
fn fetch(
    host: &Host,
    task: &TaskId,
    seq: u64,
    item: &str,
    want: &Item,
    limit: u64,
    out: &mut dyn Write,
) -> Result<std::result::Result<(), String>> {
    if want.size > limit {
        return Ok(Err(format!("{item} exceeds {limit} bytes")));
    }
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    loop {
        let args = [
            ("task", task.as_str().to_owned()),
            ("seq", seq.to_string()),
            ("item", item.to_owned()),
            ("offset", offset.to_string()),
            ("len", MAX_CHUNK.to_string()),
        ];
        let blob: Blob = match host.call_as("blob", &args, None) {
            Ok(blob) => blob,
            Err(e) => match e.downcast_ref::<remote::HostRefusal>() {
                Some(r) if r.code == "blob_unavailable" => return Ok(Err(r.message.clone())),
                _ => return Err(e),
            },
        };
        if blob.size != want.size || blob.sha256 != want.sha256 {
            return Ok(Err(format!("{item} changed on the host")));
        }
        let Some(data) = artifacts::decode_base64(&blob.data_b64) else {
            return Ok(Err(format!("{item} is not valid base64")));
        };
        if data.len() as u64 > MAX_CHUNK || offset + data.len() as u64 > want.size {
            return Ok(Err(format!("{item} chunk is too long")));
        }
        hasher.update(&data);
        out.write_all(&data)?;
        offset += data.len() as u64;
        if blob.eof {
            break;
        }
        if data.is_empty() {
            return Ok(Err(format!("{item} ended early")));
        }
    }
    let digest = remote::hex(&hasher.finalize());
    if offset != want.size || digest != want.sha256 {
        return Ok(Err(format!("{item} size or digest does not match")));
    }
    Ok(Ok(()))
}

/// Why an entry's inline text can never be accepted, if it cannot.
fn too_large(entry: &Entry) -> Option<String> {
    let over = |what: &str, value: &str, cap: usize| {
        (encoded_len(value) > cap).then(|| format!("its {what} exceeds {cap} encoded bytes"))
    };
    entry
        .summary
        .as_deref()
        .and_then(|s| over("summary", s, MAX_SUMMARY))
        .or_else(|| entry.text.as_deref().and_then(|s| over("note", s, MAX_NOTE)))
        .or_else(|| {
            entry.attachments.iter().find_map(|a| {
                over("attachment label", &a.label, MAX_FIELD).or_else(|| {
                    a.source
                        .as_deref()
                        .and_then(|s| over("attachment source", s, MAX_FIELD))
                })
            })
        })
        .or_else(|| {
            (entry.attachments.len() > artifacts::MAX_ATTACHMENTS_PER_REPORT)
                .then(|| "it has too many attachments".to_owned())
        })
}

fn fetch_entry(
    host: &Host,
    paths: &CoordPaths,
    task: &TaskId,
    value: serde_json::Value,
    expected: &HostIncarnation,
) -> Result<Fetched> {
    let seq = value["seq"].as_u64().unwrap_or(0);
    let reject = |reason: String| Ok(Fetched::Rejected { seq, reason });
    match value["kind"].as_str() {
        Some("oversized") => {
            return reject(format!(
                "the entry's {} bytes exceed the drain reply limit",
                value["size"].as_u64().unwrap_or(0)
            ));
        }
        Some("corrupt") => return reject("the entry has no readable metadata".into()),
        _ => {}
    }
    let entry: Entry = match serde_json::from_value(value) {
        Ok(entry) => entry,
        Err(e) => return reject(format!("invalid entry: {e}")),
    };
    if entry.incarnation != *expected {
        return reject("reported by another process than the one started".into());
    }
    if !matches!(
        entry.kind.as_str(),
        "done" | "blocked" | "question" | "progress" | "note"
    ) {
        return reject(format!("unknown kind {}", entry.kind));
    }
    if let Some(reason) = too_large(&entry) {
        return reject(reason);
    }
    let (result, result_failed) = match &entry.result {
        Some(item) => {
            let mut bytes = Vec::new();
            match fetch(host, task, seq, "result", item, MAX_RESULT, &mut bytes)? {
                Ok(()) => (Some(bytes), None),
                Err(reason) => (None, Some(reason)),
            }
        }
        None => (None, None),
    };
    paths.ensure()?;
    let files = tempfile::Builder::new()
        .prefix(".ingest-")
        .tempdir_in(&paths.dir)?;
    let mut failed = std::collections::BTreeMap::new();
    for a in entry.attachments.iter().filter(|a| a.mode == "staged") {
        let (Some(size), Some(sha256)) = (a.size, a.sha256.clone()) else {
            failed.insert(a.index, "no size or digest".to_owned());
            continue;
        };
        let item = format!("a{}", a.index);
        let mut file = std::fs::File::create(files.path().join(&item))?;
        let want = Item { size, sha256 };
        match fetch(
            host,
            task,
            seq,
            &item,
            &want,
            artifacts::MAX_STAGE_FILE_BYTES,
            &mut file,
        )? {
            Ok(()) => file.sync_all()?,
            Err(reason) => {
                failed.insert(a.index, reason);
            }
        }
    }
    Ok(Fetched::Valid {
        entry,
        result,
        files,
        result_failed,
        failed,
    })
}

/// Journal one host entry as rejected for good; it advances `remote_seq`.
fn reject(j: &Journal, task: &TaskId, seq: u64, reason: String, now: u64) -> Result<()> {
    let mut lock = j.lock()?;
    let Some(t) = lock.state().tasks.get(task) else {
        return Ok(());
    };
    if seq <= t.remote_seq {
        return Ok(());
    }
    let ws = t.ws.clone();
    lock.append(
        &Actor::Watcher,
        now,
        vec![(
            Some(ws),
            Some(task.clone()),
            Kind::TaskRemoteRejected { seq, reason },
        )],
    )?;
    Ok(())
}

/// Journal one fetched entry unless its sequence was already ingested. A
/// projection the journal can never hold is rejected durably instead.
fn record(
    host: &Host,
    paths: &CoordPaths,
    j: &Journal,
    task: &TaskId,
    fetched: Fetched,
    now: u64,
) -> Result<()> {
    let (entry, result, files, result_failed, failed) = match fetched {
        Fetched::Rejected { seq, reason } => return reject(j, task, seq, reason, now),
        Fetched::Valid {
            entry,
            result,
            files,
            result_failed,
            failed,
        } => (entry, result, files, result_failed, failed),
    };
    let mut lock = j.lock()?;
    let Some(t) = lock.state().tasks.get(task) else {
        return Ok(());
    };
    if entry.seq <= t.remote_seq {
        return Ok(());
    }
    let closed = t.state == TaskState::Closed;
    let (ws, next_index) = (t.ws.clone(), t.attachments.len() + 1);
    if closed {
        drop(lock);
        return reject(j, task, entry.seq, "the task was closed".into(), now);
    }
    let remote = Some(RemoteSeq {
        machine: host.machine.clone(),
        core_id: host.core_id.clone(),
        seq: entry.seq,
    });
    let mut attachments = Vec::new();
    let mut findings = Vec::new();
    let finding = |code: &str, summary: String| {
        (
            Some(ws.clone()),
            Some(task.clone()),
            Kind::ReconcileFinding {
                code: code.into(),
                summary,
            },
        )
    };
    for (offset, a) in entry.attachments.iter().enumerate() {
        let index = next_index + offset;
        let source = a.source.clone().unwrap_or_else(|| a.label.clone());
        let transfer = failed.get(&a.index);
        if let Some(why) = transfer {
            findings.push(finding(
                "remote_attachment_rejected",
                format!(
                    "Attachment {} of outbox entry {} of {} from {} kept as a reference: {why}",
                    a.label,
                    entry.seq,
                    task.as_str(),
                    host.machine
                ),
            ));
        }
        if a.mode == "staged" && transfer.is_none() {
            let fetched = files.path().join(format!("a{}", a.index));
            let (file, _) = artifacts::open_regular(&fetched, "fetched attachment")?;
            let (staged, _) = artifacts::stage_fetched(
                paths,
                &ws,
                task,
                index,
                Source {
                    label: a.label.clone(),
                    file,
                    display: source,
                    bytes: a.size.unwrap_or(0),
                    machine: Some(host.machine.clone()),
                },
            )?;
            attachments.push(staged);
        } else {
            let reason = match transfer {
                Some(why) => format!("transfer_failed: {why}"),
                None => a.reason.clone().unwrap_or_else(|| "remote_host".into()),
            };
            attachments.push(AttachmentRef {
                id: format!("{}-a{index}", task.as_str()),
                label: a.label.clone(),
                kind: artifacts::classify_kind(&a.label),
                mode: AttachmentMode::Ref,
                stored_path: None,
                source_path: source,
                bytes: a.size,
                sha256_12: None,
                reason: Some(reason),
                machine: Some(host.machine.clone()),
            });
        }
    }
    if let Some(why) = result_failed {
        findings.push(finding(
            "remote_result_rejected",
            format!(
                "The result of outbox entry {} of {} from {} was dropped: {why}",
                entry.seq,
                task.as_str(),
                host.machine
            ),
        ));
    }
    let result_path = match result {
        Some(bytes) => {
            let path = paths.result(task);
            write_atomic(&path, &bytes, SymlinkMessage::WithPath)?;
            Some(path)
        }
        None => None,
    };
    let summary = entry.summary.clone().unwrap_or_default();
    let kind = match entry.kind.as_str() {
        "note" => Kind::TaskNote {
            text: entry.text.clone().unwrap_or_default(),
            remote,
        },
        "progress" => Kind::TaskProgress {
            summary,
            attachments,
            remote,
        },
        outcome => Kind::TaskReported {
            outcome: match outcome {
                "done" => Outcome::Done,
                "blocked" => Outcome::Blocked,
                _ => Outcome::Question,
            },
            summary,
            result: result_path,
            attachments,
            remote,
        },
    };
    match lock.append(
        &Actor::Task(task.clone()),
        now,
        vec![(Some(ws), Some(task.clone()), kind)],
    ) {
        Ok(_) => {}
        Err(e) if e.downcast_ref::<EntryTooLarge>().is_some() => {
            drop(lock);
            return reject(
                j,
                task,
                entry.seq,
                "the report does not fit one journal entry".into(),
                now,
            );
        }
        Err(e) => return Err(e),
    }
    // The report is journaled first: a crash here loses only the warnings.
    if !findings.is_empty() {
        lock.append(&Actor::Watcher, now, findings)?;
    }
    Ok(())
}

/// Ingest everything the host still holds for `task`, taking the drain lock.
pub fn drain(host: &Host, paths: &CoordPaths, task: &TaskId, now: &dyn Fn() -> u64) -> Result<usize> {
    let lock = drain_lock(paths, task, Duration::from_millis(200))?;
    drain_locked(host, paths, task, now, &lock)
}

/// Ingest everything the host still holds for `task`, acknowledging each
/// batch only after it is journaled. Entries the journal already has (a crash
/// came between the append and the ack) are skipped and acknowledged.
/// Returns the number of entries the host listed.
pub fn drain_locked(
    host: &Host,
    paths: &CoordPaths,
    task: &TaskId,
    now: &dyn Fn() -> u64,
    _lock: &DrainLock,
) -> Result<usize> {
    let j = Journal::with_context(paths, super::new_op()?, None)?;
    let mut seen = 0;
    loop {
        let state = j.read_state()?;
        let t = state.tasks.get(task).context("unknown task")?;
        let Some(binding) = t.remote_binding.clone() else {
            return Ok(seen);
        };
        if binding.core_id != host.core_id {
            return Ok(seen);
        }
        let ingested = t.remote_seq;
        let args = [("task", task.as_str().to_owned()), ("after", "0".to_owned())];
        let drained: Drained = host.call_as("drain", &args, None)?;
        if drained.entries.is_empty() {
            anyhow::ensure!(!drained.more, "host listed no entries but more to come");
            return Ok(seen);
        }
        seen += drained.entries.len();
        let mut upto = 0;
        let mut handled = std::collections::BTreeSet::new();
        for value in drained.entries {
            let seq = value["seq"].as_u64().unwrap_or(0);
            upto = upto.max(seq);
            if seq <= ingested || !handled.insert(seq) {
                continue;
            }
            let fetched = fetch_entry(host, paths, task, value, &binding.incarnation)?;
            record(host, paths, &j, task, fetched, now())?;
        }
        let args = [("task", task.as_str().to_owned()), ("upto", upto.to_string())];
        host.call("ack", &args, None)?;
        if !drained.more {
            return Ok(seen);
        }
    }
}
