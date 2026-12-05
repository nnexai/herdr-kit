//! Remote work off the watcher loop. Every call to a delegate host — the
//! authenticated observation of a remote agent, outbox drains, launch
//! recovery, cleanup retries and session discovery — runs on one worker
//! thread per pinned core with a bounded queue and per-call timeouts. The
//! watcher loop only submits jobs and consumes their results, so a stalled
//! host never delays local ticks, events or the heartbeat.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};

use super::adapter::Term;
use super::ids::TaskId;
use super::ingest;
use super::kinds::{Actor, Kind};
use super::journal::Journal;
use super::paths::CoordPaths;
use super::remote::Host;
use super::remote_place;
use super::rules::Action;
use super::state::{Intent, Task};

/// Jobs one worker queues before refusing more; a refused job is submitted
/// again on a later pass.
const QUEUE: usize = 16;

/// What the host says about a remote task's agent.
#[derive(Clone, Debug)]
pub enum View {
    /// The bound, original agent runs; its terminal as the host reports it.
    Live(Term),
    /// The authenticated host says the agent ended or was replaced. `drained`
    /// tells whether everything it filed was ingested after that was seen.
    Lost {
        replaced: bool,
        missing: bool,
        drained: bool,
    },
    /// Nothing can be concluded: the host could not be asked or answered oddly.
    Unknown,
}
/// The latest observation of a remote task.
#[derive(Clone, Debug)]
pub struct Observed {
    pub view: View,
}

pub enum Job {
    Observe(Box<Task>),
    Drain(TaskId),
    Settle(Box<Intent>),
    Cleanup(Box<Task>),
    Session(Box<Task>),
    /// Confirm the agent with its host right before the watcher's send.
    Confirm { task: Box<Task>, send: Action },
}
impl Job {
    fn key(&self) -> (String, &'static str) {
        match self {
            Job::Observe(t) => (t.id.as_str().to_owned(), "observe"),
            Job::Drain(id) => (id.as_str().to_owned(), "drain"),
            Job::Settle(i) => (intent_key(i), "settle"),
            Job::Cleanup(t) => (t.id.as_str().to_owned(), "cleanup"),
            Job::Session(t) => (t.id.as_str().to_owned(), "session"),
            Job::Confirm { task, .. } => (task.id.as_str().to_owned(), "confirm"),
        }
    }
}
pub enum Done {
    Observed { task: TaskId, observed: Observed },
    Drained { task: TaskId, ok: bool },
    Confirmed { task: TaskId, send: Action, term: Option<Term> },
    Finished { key: String, job: &'static str },
}
impl Done {
    fn key(&self) -> (String, &'static str) {
        match self {
            Done::Observed { task, .. } => (task.as_str().to_owned(), "observe"),
            Done::Drained { task, .. } => (task.as_str().to_owned(), "drain"),
            Done::Confirmed { task, .. } => (task.as_str().to_owned(), "confirm"),
            Done::Finished { key, job } => (key.clone(), job),
        }
    }
}
/// The job key of a remote tab intent.
pub fn intent_key(i: &Intent) -> String {
    format!("intent-{}", i.seq)
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Run one job against its host. Errors are logged and leave state alone.
fn run(paths: &CoordPaths, host: &Host, job: Job) -> Done {
    let now = || wall_ms();
    match job {
        Job::Observe(t) => {
            let view = observe(paths, host, &t);
            Done::Observed {
                task: t.id.clone(),
                observed: Observed { view },
            }
        }
        Job::Drain(task) => {
            let ok = match ingest::drain(host, paths, &task, &now) {
                Ok(_) => true,
                Err(e) => {
                    eprintln!("watch drain {}: {e:#}", task.as_str());
                    false
                }
            };
            Done::Drained { task, ok }
        }
        Job::Settle(intent) => {
            if let Err(e) = remote_place::recover_intent(paths, host, &intent, &now) {
                eprintln!("watch reconcile: remote intent {}: {e:#}", intent.seq);
            }
            Done::Finished {
                key: intent_key(&intent),
                job: "settle",
            }
        }
        Job::Cleanup(t) => {
            if let Err(e) = remote_place::cleanup(paths, host, &t, &now) {
                eprintln!("watch cleanup {}: {e:#}", t.id.as_str());
            }
            Done::Finished {
                key: t.id.as_str().to_owned(),
                job: "cleanup",
            }
        }
        Job::Session(t) => {
            if let Some(session) = remote_place::session(host, &t.id, t.session.clone(), 0)
                .filter(|s| s.id.is_some())
            {
                let appended = Journal::with_context(paths, "watch".into(), None).and_then(|j| {
                    j.lock()?.append(
                        &Actor::Watcher,
                        now(),
                        vec![(
                            Some(t.ws.clone()),
                            Some(t.id.clone()),
                            Kind::TaskSession { session },
                        )],
                    )
                });
                if let Err(e) = appended {
                    eprintln!("watch session {}: {e:#}", t.id.as_str());
                }
            }
            Done::Finished {
                key: t.id.as_str().to_owned(),
                job: "session",
            }
        }
        Job::Confirm { task, send } => {
            let term = remote_place::confirm(host, &task)
                .map_err(|e| eprintln!("watch send {}: {e:#}", task.id.as_str()))
                .ok();
            Done::Confirmed {
                task: task.id.clone(),
                send,
                term,
            }
        }
    }
}

/// Ask the host about the task's bound agent. A loss is reported only once
/// a drain started after it was seen has completed or failed.
fn observe(paths: &CoordPaths, host: &Host, t: &Task) -> View {
    let Some(binding) = &t.remote_binding else {
        return View::Unknown;
    };
    let verified = match host.verify(t.id.as_str()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("watch observe {}: {e:#}", t.id.as_str());
            return View::Unknown;
        }
    };
    let (replaced, missing) = match verified.state.as_str() {
        "bound" if verified.bound_to(binding) => {
            let Some(mut term) = verified.term else {
                return View::Unknown;
            };
            term.address = host.address(&binding.incarnation.terminal);
            return View::Live(term);
        }
        "bound" | "replaced" => (true, false),
        "finished" => (false, false),
        "missing" => (false, true),
        _ => return View::Unknown,
    };
    let drained = ingest::drain(host, paths, &t.id, &wall_ms)
        .map_err(|e| eprintln!("watch drain {}: {e:#}", t.id.as_str()))
        .is_ok();
    View::Lost {
        replaced,
        missing,
        drained,
    }
}

/// The remote workers of one watcher.
pub struct Workers {
    paths: CoordPaths,
    by_core: BTreeMap<String, SyncSender<(Host, Job)>>,
    done_tx: Sender<Done>,
    done_rx: Receiver<Done>,
    busy: BTreeSet<(String, &'static str)>,
}
impl Workers {
    pub fn new(paths: CoordPaths) -> Self {
        let (done_tx, done_rx) = mpsc::channel();
        Self {
            paths,
            by_core: BTreeMap::new(),
            done_tx,
            done_rx,
            busy: BTreeSet::new(),
        }
    }
    /// Whether a job of this kind for the task is queued or running.
    pub fn busy(&self, key: &str, job: &'static str) -> bool {
        self.busy.contains(&(key.to_owned(), job))
    }
    /// Queue a job on the host's worker; `false` when one is already queued
    /// or the queue is full.
    pub fn submit(&mut self, host: &Host, job: Job) -> bool {
        let key = job.key();
        if self.busy.contains(&key) {
            return false;
        }
        let tx = self.by_core.entry(host.core_id.clone()).or_insert_with(|| {
            let (tx, rx) = mpsc::sync_channel::<(Host, Job)>(QUEUE);
            let done = self.done_tx.clone();
            let paths = self.paths.clone();
            std::thread::spawn(move || {
                for (host, job) in rx {
                    if done.send(run(&paths, &host, job)).is_err() {
                        break;
                    }
                }
            });
            tx
        });
        match tx.try_send((host.clone(), job)) {
            Ok(()) => {
                self.busy.insert(key);
                true
            }
            Err(TrySendError::Full(_)) => false,
            Err(TrySendError::Disconnected(_)) => {
                self.by_core.remove(&host.core_id);
                false
            }
        }
    }
    /// Whether nothing is queued or running.
    #[cfg(test)]
    pub fn idle(&self) -> bool {
        self.busy.is_empty()
    }
    /// Results that arrived since the last call.
    pub fn finished(&mut self) -> Vec<Done> {
        let done: Vec<Done> = self.done_rx.try_iter().collect();
        for d in &done {
            self.busy.remove(&d.key());
        }
        done
    }
}
