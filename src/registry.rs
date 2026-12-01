//! Which worktree holds which ports, persisted across runs and across processes.
//!
//! `ports::allocate` reads live machine state, so on its own it cannot promise an
//! instance the same ports twice. Writing the decision down is what makes it stable, and
//! the file lock is what keeps two simultaneous `grove up` calls from picking the same
//! block before either has started listening.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use crate::ports;
use crate::resolve::Resolved;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub worktree: PathBuf,
    pub slug: String,
    pub ports: BTreeMap<String, u16>,
    /// Live services, by name. Persisted because `down` runs in a different process than
    /// the `up` that started them.
    #[serde(default)]
    pub services: BTreeMap<String, crate::supervise::Handle>,
    #[serde(default)]
    pub db_name: Option<String>,
    /// Where `db_name` lives. Recorded while the worktree still exists, because `prune`
    /// runs after it is gone — and with it the `.grove.toml` that named the datastore.
    #[serde(default)]
    pub db_resource: Option<DbResource>,
    /// The network mode most recently rendered for this instance. Missing on registries
    /// written before exposure existed, which is safely loopback-only.
    #[serde(default)]
    pub exposure: crate::exposure::Exposure,
    /// Unix seconds at the last command that meant someone was working here. Optional
    /// because entries written before this existed have no answer, and guessing one would
    /// make every instance on an upgraded machine look abandoned.
    #[serde(default)]
    pub last_used: Option<u64>,
    /// Where this instance's service logs live, which also names the repo it belongs to.
    /// Persisted because it derives from `Resolved::state_key`, which hangs off the main
    /// worktree — a path the idle sweep has no other way to reach, since it reads the
    /// registry and never resolves a sibling's worktree.
    #[serde(default)]
    pub instance_dir: Option<PathBuf>,
    /// Git-ignored bytes under the worktree, measured after `setup` ran — the moment the
    /// number changes, and the only walk of node_modules worth paying for. None on entries
    /// written before this existed and on worktrees where no setup has run.
    #[serde(default)]
    pub disk_bytes: Option<u64>,
    /// Who ran the last `up` or `restart`; None for older entries or starts outside herdr.
    #[serde(default)]
    pub started_by: Option<String>,
    /// Which store entry each service's dependencies came from, by service name.
    /// Recorded so `prune` can tell an entry somebody would link from again from one
    /// nobody will — the store itself has no way to know who uses it.
    #[serde(default)]
    pub cache_keys: BTreeMap<String, String>,
    /// Its port block was handed back by `grove release` or taken by an exhausted `up`.
    /// Kept apart from empty `ports`, which is also what a repo declaring no ports has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub released: bool,
}

/// Enough to reach a datastore without the config that declared it: the port to speak to,
/// and the name grove derives its container name from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbResource {
    pub name: String,
    pub port: u16,
}

impl Entry {
    /// Seconds since the last grove command in this instance's worktree, or None when
    /// none has been recorded.
    ///
    /// Service logs deliberately do not count. A backend answering health checks writes a
    /// line every few seconds for as long as it runs, so any log-based signal marks every
    /// instance busy forever and nothing is ever stopped. The cost is that an agent
    /// driving a browser against the instance for hours without running a grove command
    /// looks idle; its next `up`, `run` or `logs` brings the instance back on its ports.
    pub fn idle_seconds(&self, now: u64) -> Option<u64> {
        Some(now.saturating_sub(self.last_used?))
    }

    /// The idle age every sweep and report judges by: [`Entry::idle_seconds`], except
    /// that live tests or agents in the worktree mean someone is working here (None).
    /// Observed, never persisted: looking must not move the clock.
    pub fn effective_idle(&self, now: u64, activity: &crate::top::Activity) -> Option<u64> {
        if activity.is_busy(&self.worktree) {
            None
        } else {
            self.idle_seconds(now)
        }
    }

    /// Any service still answering. A recorded pid says only that something started once.
    pub fn is_running(&self) -> bool {
        self.services.values().any(crate::supervise::is_alive)
    }

    /// Why grove can no longer act on this instance's worktree, or None while it can.
    /// The one definition `ls`, `prune`, `health` and the commands that resolve a worktree
    /// all share, so they cannot disagree about what `grove prune` will reclaim.
    pub fn orphaned(&self) -> Option<Orphan> {
        if !self.worktree.exists() {
            Some(Orphan::Gone)
        } else if !crate::resolve::is_worktree(&self.worktree) {
            Some(Orphan::NotGit)
        } else {
            None
        }
    }

    pub fn is_orphaned(&self) -> bool {
        self.orphaned().is_some()
    }

    /// Stopped, holding a block, and untouched for [`RECLAIM_AFTER`]: nobody loses ports
    /// they are using if this block goes to someone else. An unknown idle age predates the
    /// idle clock, so it is the oldest of all.
    pub fn is_reclaimable(&self, now: u64) -> bool {
        !self.ports.is_empty()
            && !self.is_running()
            && self
                .idle_seconds(now)
                .is_none_or(|age| age >= RECLAIM_AFTER)
    }
}

/// How long a stopped instance sits untouched before an exhausted `up` may take its block.
pub const RECLAIM_AFTER: u64 = 3600;

/// How an instance lost its worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orphan {
    /// The directory is gone.
    Gone,
    /// The directory survived `git worktree remove` as a husk — typically a dev server
    /// rewrote `node_modules/.vite` after git deleted the tree — so nothing that needs git
    /// can resolve it.
    NotGit,
}

impl std::fmt::Display for Orphan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Orphan::Gone => "no longer exists",
            Orphan::NotGit => "is no longer a git worktree",
        })
    }
}

/// An age as a person would say it, for a column read at a glance while deciding what to
/// stop. Two units at most: "1h30m" is worth the extra word, "1h30m12s" is not.
pub fn human_age(seconds: u64) -> String {
    let (days, hours) = (seconds / 86_400, seconds % 86_400 / 3600);
    let (minutes, secs) = (seconds % 3600 / 60, seconds % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, _) => format!("{minutes}m"),
        (0, _, 0) => format!("{hours}h"),
        (0, _, _) => format!("{hours}h{minutes}m"),
        (_, 0, _) => format!("{days}d"),
        (_, _, _) => format!("{days}d{hours}h"),
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    instances: BTreeMap<String, Entry>,
}

pub struct Registry {
    path: PathBuf,
}

impl Registry {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Registry { path: path.into() }
    }

    /// Default location: `$XDG_STATE_HOME/grove/registry.json`.
    pub fn default_path() -> Result<PathBuf> {
        let base = match std::env::var_os("XDG_STATE_HOME") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => {
                let home = std::env::var_os("HOME").context("HOME is not set")?;
                PathBuf::from(home).join(".local/state")
            }
        };
        Ok(base.join("grove/registry.json"))
    }

    /// Ports for this worktree, allocating a block the first time and returning the same
    /// block every time after.
    pub fn reserve(&self, resolved: &Resolved, names: &[String]) -> Result<Entry> {
        self.with_lock(|state| {
            let key = key(&resolved.worktree);

            if let Some(existing) = state.instances.get(&key)
                && names.iter().all(|n| existing.ports.contains_key(n))
            {
                return Ok(existing.clone());
            }

            // Everything another instance already holds, whether or not it is listening
            // yet — a reserved-but-not-started block is invisible to a bind test.
            let taken: HashSet<u16> = state
                .instances
                .iter()
                .filter(|(k, _)| *k != &key)
                .flat_map(|(_, e)| e.ports.values().copied())
                .collect();

            let ports = match ports::allocate_avoiding(
                &resolved.state_key(),
                &resolved.slug,
                names,
                &taken,
            ) {
                Ok(ports) => ports,
                Err(error) => {
                    let Some(exhausted) = error.downcast_ref::<ports::Exhausted>() else {
                        return Err(error);
                    };
                    let range = exhausted.range.clone();
                    match reclaim(state, &key, &range, names, &taken) {
                        Some(ports) => ports,
                        None => {
                            let others = state
                                .instances
                                .iter()
                                .filter(|(k, _)| *k != &key)
                                .map(|(_, e)| e);
                            anyhow::bail!(
                                ports::Pressure::of(&range, others).exhausted_message(&range)
                            );
                        }
                    }
                }
            };

            // A released instance keeps its database, owner and history; only the block
            // is new. Anything else is a first reservation.
            let entry = match state.instances.get(&key) {
                Some(existing) => Entry {
                    ports,
                    released: false,
                    ..existing.clone()
                },
                None => Entry {
                    worktree: resolved.worktree.clone(),
                    slug: resolved.slug.clone(),
                    ports,
                    services: BTreeMap::new(),
                    db_name: None,
                    db_resource: None,
                    exposure: crate::exposure::Exposure::default(),
                    last_used: None,
                    instance_dir: None,
                    disk_bytes: None,
                    started_by: None,
                    cache_keys: BTreeMap::new(),
                    released: false,
                },
            };
            state.instances.insert(key, entry.clone());
            Ok(entry)
        })
    }

    /// Persist an entry that changed — new service pids, a resolved database name.
    pub fn record(&self, entry: &Entry) -> Result<()> {
        self.with_lock(|state| {
            let mut entry = entry.clone();
            // The idle clock only ever moves forward. Callers hold an `Entry` read before
            // they started working, and writing it back verbatim would roll the touch
            // that command just made back to whatever it was minutes earlier.
            if let Some(stored) = state.instances.get(&key(&entry.worktree)) {
                entry.last_used = entry.last_used.max(stored.last_used);
                // Ownership has a dedicated setter. A snapshot opened before that setter
                // must not overwrite the current owner when it records service handles.
                entry.started_by = stored.started_by.clone();
                // Exposure has a dedicated setter. A command that opened the instance
                // before a mode switch may still record pids or database metadata later;
                // that unrelated stale write must not reopen or close the network boundary.
                entry.exposure = stored.exposure.clone();
            }
            state.instances.insert(key(&entry.worktree), entry);
            Ok(())
        })
    }

    /// Mark this instance as worked in. Separate from `record` because it must not
    /// overwrite service pids a concurrent `up` has just written.
    pub fn touch(&self, worktree: &Path) -> Result<()> {
        self.with_lock(|state| {
            if let Some(entry) = state.instances.get_mut(&key(worktree)) {
                entry.last_used = Some(now());
            }
            Ok(())
        })
    }

    /// Recheck and stop under the registry lock so a concurrent touch or restart
    /// cannot replace activity or service handles between the decision and the stop.
    /// `activity` is sampled by the caller before this takes the lock: `ps` is too slow
    /// to run while every other grove command waits.
    pub fn stop_if_idle(
        &self,
        candidate: &Entry,
        window: std::time::Duration,
        activity: &crate::top::Activity,
    ) -> Result<bool> {
        self.with_lock(|state| {
            let Some(entry) = state.instances.get_mut(&key(&candidate.worktree)) else {
                return Ok(false);
            };
            if entry.services != candidate.services
                || entry
                    .effective_idle(now(), activity)
                    .is_none_or(|age| age < window.as_secs())
            {
                return Ok(false);
            }
            for handle in entry.services.values() {
                crate::supervise::stop(handle)?;
            }
            entry.services.clear();
            Ok(true)
        })
    }

    pub fn set_exposure(&self, worktree: &Path, exposure: crate::exposure::Exposure) -> Result<()> {
        self.with_lock(|state| {
            let entry = state
                .instances
                .get_mut(&key(worktree))
                .context("the instance is not registered")?;
            entry.exposure = exposure;
            Ok(())
        })
    }

    pub fn set_started_by(&self, worktree: &Path, started_by: Option<String>) -> Result<()> {
        self.with_lock(|state| {
            let entry = state
                .instances
                .get_mut(&key(worktree))
                .context("the instance is not registered")?;
            entry.started_by = started_by;
            Ok(())
        })
    }

    pub fn get(&self, worktree: &Path) -> Result<Option<Entry>> {
        Ok(self.read()?.instances.get(&key(worktree)).cloned())
    }

    pub fn list(&self) -> Result<Vec<Entry>> {
        Ok(self.read()?.instances.into_values().collect())
    }

    pub fn release(&self, worktree: &Path) -> Result<()> {
        self.with_lock(|state| {
            state.instances.remove(&key(worktree));
            Ok(())
        })
    }

    /// Hand back a stopped instance's port block, keeping everything else about it. Checked
    /// under the lock, so a service started since the caller looked is never cut loose.
    /// Returns the ports it held, or None when it held none.
    pub fn drop_ports(&self, worktree: &Path) -> Result<Option<BTreeMap<String, u16>>> {
        self.with_lock(|state| {
            let entry = state
                .instances
                .get_mut(&key(worktree))
                .context("the instance is not registered")?;
            if entry.is_running() {
                anyhow::bail!(
                    "{} is running; `grove down {}` first, then release its ports",
                    entry.slug,
                    entry.slug
                );
            }
            if entry.ports.is_empty() {
                return Ok(None);
            }
            entry.released = true;
            Ok(Some(std::mem::take(&mut entry.ports)))
        })
    }

    /// Drop orphaned entries (see [`Entry::orphaned`]), so a deleted worktree stops holding ports.
    /// Returns what was dropped, so callers can report it rather than reclaiming silently.
    pub fn reap(&self) -> Result<Vec<Entry>> {
        self.with_lock(|state| {
            let gone: Vec<String> = state
                .instances
                .iter()
                .filter(|(_, e)| e.is_orphaned())
                .map(|(k, _)| k.clone())
                .collect();
            Ok(gone
                .into_iter()
                .filter_map(|k| state.instances.remove(&k))
                .collect())
        })
    }

    /// Drop one stopped instance whose worktree is still there, for `prune` once it has
    /// shown the work is done. Rechecked under the lock: an instance a concurrent `up`
    /// started is kept and None comes back. Leftover handles are stopped before the entry
    /// goes, since the pids leave with it.
    pub fn forget_if_stopped(&self, worktree: &Path) -> Result<Option<Entry>> {
        self.with_lock(|state| {
            let key = key(worktree);
            match state.instances.get(&key) {
                Some(entry) if !entry.is_running() => {
                    for handle in entry.services.values() {
                        crate::supervise::stop(handle)?;
                    }
                    Ok(state.instances.remove(&key))
                }
                _ => Ok(None),
            }
        })
    }

    /// Read-modify-write under an exclusive lock on a sidecar file. The lock is a
    /// separate file because the registry itself is replaced by rename, which would
    /// otherwise hand the next writer a lock on an unlinked inode.
    fn with_lock<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }

        let lock_path = self.path.with_extension("lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        crate::timing::progress("instance registry lock", || lock.lock())
            .with_context(|| format!("locking {}", lock_path.display()))?;

        let result = (|| {
            let mut state = self.read()?;
            let out = f(&mut state)?;
            self.write(&state)?;
            Ok(out)
        })();

        let _ = lock.unlock();
        result
    }

    fn read(&self) -> Result<State> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) if text.trim().is_empty() => Ok(State::default()),
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("parsing {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    fn write(&self, state: &State) -> Result<()> {
        let text = serde_json::to_string_pretty(state)?;
        let temporary = self.path.with_extension("json.new");
        std::fs::write(&temporary, text)
            .with_context(|| format!("writing {}", temporary.display()))?;
        std::fs::rename(&temporary, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        Ok(())
    }
}

/// The block of the stopped instance idle the longest that is actually free to hand out,
/// taken from it on the spot. One line on stderr names the loser: an instance that comes
/// back up on new ports should not be a mystery.
fn reclaim(
    state: &mut State,
    key: &str,
    range: &std::ops::Range<u16>,
    names: &[String],
    taken: &HashSet<u16>,
) -> Option<BTreeMap<String, u16>> {
    let now = now();
    let mut candidates: Vec<(&String, &Entry)> = state
        .instances
        .iter()
        .filter(|(k, e)| k.as_str() != key && e.is_reclaimable(now))
        .collect();
    candidates.sort_by_key(|(_, e)| e.idle_seconds(now).map(std::cmp::Reverse));

    let (victim, ports) = candidates.into_iter().find_map(|(k, e)| {
        let theirs: HashSet<u16> = e.ports.values().copied().collect();
        let others: HashSet<u16> = taken.difference(&theirs).copied().collect();
        ports::take_block(range, &e.ports, names, &others).map(|p| (k.clone(), p))
    })?;

    let entry = state.instances.get_mut(&victim)?;
    let idle = entry
        .idle_seconds(now)
        .map(|age| format!("idle {}", human_age(age)))
        .unwrap_or_else(|| "idle age unknown".to_string());
    let (low, high) = (ports.values().min()?, ports.values().max()?);
    eprintln!(
        "grove: no free port block; took {low}-{high} from stopped {} ({idle}), its next `grove up` gets a new block",
        entry.slug
    );
    entry.ports.clear();
    entry.released = true;
    Some(ports)
}

fn key(worktree: &Path) -> String {
    worktree.to_string_lossy().into_owned()
}
