//! Doctor for the machine: everything on it that is costing someone, and what ends it.
//!
//! Read-only on purpose. The reader is usually deciding whether the machine is the
//! problem, and a report that changes the machine while being read is one nobody can
//! reason from. Every FAIL carries the command that fixes it, the way `doctor` does.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use crate::doctor::Verdict;
use crate::footprint::human_size;
use crate::registry::{Entry, human_age};
use crate::{load, ports, registry, store};

/// The window past which a running instance counts as forgotten. Generous on purpose:
/// an instance someone stepped away from for lunch has to survive it, because whoever
/// reads the report cannot tell a forgotten box from a colleague's.
pub const IDLE_WINDOW: &str = "2h";

pub fn check(cwd: &Path) -> Result<Vec<Verdict>> {
    let entries = crate::instance::registry()?.list()?;
    let now = registry::now();
    let mut verdicts = listeners(&entries);
    verdicts.extend(mongo_fds(&entries));
    verdicts.push(orphans(&entries));
    verdicts.push(port_blocks(&entries));
    verdicts.push(disk(cwd, &entries));
    verdicts.push(idle(
        &entries,
        now,
        &crate::top::Activity::sample(&entries),
    )?);
    verdicts.extend(store_state(&entries)?);
    verdicts.extend(unmanaged(cwd, &entries));
    verdicts.extend(git_maintenance(
        &git_common_dirs(&entries),
        SystemTime::now(),
    ));
    verdicts.push(memory());
    verdicts.push(machine(&entries));
    verdicts.extend(
        entries
            .iter()
            .filter(|entry| entry.is_running())
            .map(|entry| {
                Verdict::Ok(running_owner_line(
                    &entry.slug,
                    &entry.worktree,
                    entry.started_by.as_deref(),
                ))
            }),
    );
    Ok(verdicts)
}

fn running_owner_line(slug: &str, worktree: &Path, started_by: Option<&str>) -> String {
    match started_by {
        Some(owner) => format!(
            "{slug} running, started by {owner}; worktree {}",
            worktree.display()
        ),
        None => format!(
            "{slug} running, unknown owner (started before grove 0.1.51 or outside herdr); worktree {}; find out: grove status {slug} lists its pids, ps -o pid,ppid,command -p <pid> shows who launched them",
            worktree.display()
        ),
    }
}

/// The finding this command exists for: a listener on a grove port with no running
/// instance behind it — a `down` that missed a child, a server from an older grove, a
/// squatter. grove cannot stop it, because no handle it holds names that process; so the
/// report names it, and the command that ends it.
fn listeners(entries: &[Entry]) -> Vec<Verdict> {
    let running: HashSet<u16> = entries
        .iter()
        .filter(|e| e.is_running())
        .flat_map(|e| e.ports.values().copied())
        .collect();
    let reserved: BTreeMap<u16, &Entry> = entries
        .iter()
        .flat_map(|e| e.ports.values().map(move |p| (*p, e)))
        .collect();
    // The shared datastore listens inside the range on every machine, and it is nobody's
    // stray. Each instance records where its database lives, so no config is needed to
    // tell a datastore from a server a `down` missed.
    let datastores: BTreeMap<u16, &str> = entries
        .iter()
        .filter_map(|e| e.db_resource.as_ref())
        .map(|db| (db.port, db.name.as_str()))
        .collect();
    let docker_containers = docker_containers();
    let mut verdicts: Vec<Verdict> = datastores
        .iter()
        .map(|(port, name)| {
            if ports::is_free(*port) {
                Verdict::Warn(format!(
                    "datastore {name} recorded on port {port} is not answering; grove up starts it"
                ))
            } else if let Some(owner) = listener(*port) {
                if let Some(kind) = forwarder_kind(&owner.full_command) {
                    return forwarder_verdict(*port, &owner, kind, &docker_containers, entries);
                }
                Verdict::Ok(format!("datastore {name} listening on port {port}"))
            } else {
                Verdict::Ok(format!("datastore {name} listening on port {port}"))
            }
        })
        .collect();
    let range = ports::range();
    let strays: Vec<u16> = range
        .clone()
        .filter(|port| {
            !running.contains(port) && !datastores.contains_key(port) && !ports::is_free(*port)
        })
        .collect();
    if strays.is_empty() {
        verdicts.push(Verdict::Ok(format!(
            "nothing listens on {}..{} without a running instance",
            range.start, range.end
        )));
        return verdicts;
    }
    verdicts.extend(strays.into_iter().map(|port| {
        let owner = listener(port);
        if let Some(owner) = owner.as_ref()
            && let Some(kind) = forwarder_kind(&owner.full_command)
        {
            return forwarder_verdict(port, owner, kind, &docker_containers, entries);
        }
        let who = match &owner {
            Some(o) => format!(" (pid {}, {})", o.pid, o.command),
            None => String::new(),
        };
        let reserved_by = match reserved.get(&port) {
            Some(e) if e.is_orphaned() => {
                format!("; reserved by {}, which is orphaned", e.slug)
            }
            Some(e) => format!("; reserved by {} (stopped)", e.slug),
            None => "; not a port grove reserved".to_string(),
        };
        let fix = match &owner {
            Some(o) => format!(
                "kill -TERM -{}   # its process group; no grove handle reaches it",
                o.pgid
            ),
            None => format!("lsof -iTCP:{port} -sTCP:LISTEN   # names the process"),
        };
        Verdict::Fail {
            what: format!(
                "port {port} is listening{who} but no instance is running there{reserved_by}"
            ),
            fix,
        }
    }));
    verdicts
}

struct Listener {
    pid: u32,
    pgid: u32,
    command: String,
    full_command: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwarderKind {
    Colima,
    Lima,
    DockerDesktop,
    DockerProxy,
    Podman,
    SshForward,
    OrbStack,
}

impl ForwarderKind {
    fn label(self) -> &'static str {
        match self {
            Self::Colima => "colima",
            Self::Lima => "lima",
            Self::DockerDesktop => "Docker Desktop",
            Self::DockerProxy => "docker-proxy",
            Self::Podman => "podman",
            Self::SshForward => "ssh -L",
            Self::OrbStack => "OrbStack",
        }
    }
}

const FORWARDER_PATTERNS: &[(&[&str], ForwarderKind)] = &[
    (&["colima"], ForwarderKind::Colima),
    (&["_lima/", ".lima/"], ForwarderKind::Lima),
    (&["docker-proxy"], ForwarderKind::DockerProxy),
    (&["vpnkit", "com.docker"], ForwarderKind::DockerDesktop),
    (&["gvproxy", "gvforwarder"], ForwarderKind::Podman),
    (&["OrbStack", "orbstack"], ForwarderKind::OrbStack),
];

fn forwarder_kind(command: &str) -> Option<ForwarderKind> {
    let executable = command.split_whitespace().next().unwrap_or_default();
    if matches!(executable.rsplit('/').next(), Some("lima" | "limactl")) {
        return Some(ForwarderKind::Lima);
    }
    for (patterns, kind) in FORWARDER_PATTERNS {
        if patterns.iter().any(|pattern| command.contains(pattern)) {
            return Some(*kind);
        }
    }
    let lower = command.to_ascii_lowercase();
    (lower.starts_with("ssh:") && lower.contains("[mux]"))
        .then_some(ForwarderKind::SshForward)
        .or_else(|| {
            (lower.starts_with("ssh ")
                && lower
                    .split_whitespace()
                    .any(|arg| arg.starts_with("-l") || arg.starts_with("-r")))
            .then_some(ForwarderKind::SshForward)
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PublishedContainer {
    name: String,
    ports: HashSet<u16>,
}

fn parse_docker_ps(text: &str) -> Vec<PublishedContainer> {
    text.lines()
        .filter_map(|line| {
            let (name, ports) = line.split_once('\t')?;
            let ports = ports
                .split(',')
                .filter_map(|binding| binding.split_once("->").map(|(host, _)| host.trim()))
                .filter_map(|host| host.rsplit_once(':').map(|(_, port)| port))
                .filter_map(|port| port.parse().ok())
                .collect();
            Some(PublishedContainer {
                name: name.to_string(),
                ports,
            })
        })
        .collect()
}

fn docker_containers() -> Vec<PublishedContainer> {
    let Ok(mut child) = Command::new("docker")
        .args(["ps", "--format", "{{.Names}}\t{{.Ports}}"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return Vec::new(),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let mut output = Vec::new();
    use std::io::Read;
    if child
        .stdout
        .take()
        .is_none_or(|mut stdout| stdout.read_to_end(&mut output).is_err())
    {
        return Vec::new();
    }
    parse_docker_ps(&String::from_utf8_lossy(&output))
}

fn forwarder_verdict(
    port: u16,
    owner: &Listener,
    kind: ForwarderKind,
    containers: &[PublishedContainer],
    entries: &[Entry],
) -> Verdict {
    let container = containers.iter().find(|c| c.ports.contains(&port));
    match container {
        Some(container)
            if entries
                .iter()
                .filter_map(|e| e.db_resource.as_ref())
                .any(|db| container.name == format!("grove-{}", db.name))
                // grove names every container it runs `grove-<resource>`
                // (resource::container_name); with no instance registered, the shared
                // datastore still answers here.
                || container.name.starts_with("grove-") =>
        {
            Verdict::Ok(format!(
                "port {port} is held by {}'s forward to {}; that's expected",
                kind.label(),
                container.name
            ))
        }
        Some(container) => Verdict::Warn(format!(
            "port {port} is published by container {} via {}; inspect: docker ps --filter publish={port}",
            container.name,
            kind.label()
        )),
        None => Verdict::Warn(format!(
            "port {port} is held by {}'s port forward (pid {}); a container behind it, not a stray server; inspect: docker ps --filter publish={port}",
            kind.label(),
            owner.pid
        )),
    }
}

/// Who holds a port, via lsof and ps — both on macOS and Linux — or None when neither
/// answers, which the caller reports as such rather than guessing.
fn listener(port: u16) -> Option<Listener> {
    let out = Command::new("lsof")
        .args(["-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .output()
        .ok()?;
    let pid: u32 = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()?;
    let ps = Command::new("ps")
        .args(["-o", "pgid=,command=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let line = String::from_utf8_lossy(&ps.stdout);
    let (pgid, command) = line.trim().split_once(char::is_whitespace)?;
    let full_command = command.trim().to_string();
    Some(Listener {
        pid,
        pgid: pgid.trim().parse().ok()?,
        command: full_command.chars().take(60).collect(),
        full_command,
    })
}

/// What frees descriptors on a shared mongod, in the order to try them.
const FD_CURE: &str = "`grove prune --purge` (`--dry-run` first) drops the databases of orphaned instances (worktree gone) and of stopped ones whose t3 thread is settled or PR merged/closed; plain `grove prune` keeps them; `grove clean` (dry run, then `--yes`) removes idle worktrees with pushed commits or merged/closed PRs, which makes their instances orphans for the next `grove prune --purge`; `grove release --stopped` only frees ports and keeps the data, so it frees no descriptors";

/// The shared mongod keeps a few files open per collection and index of every database
/// it holds, and WiredTiger panics, taking the container down, on the first open past
/// the limit. Nothing else warns before that.
fn mongo_fds(entries: &[Entry]) -> Vec<Verdict> {
    let names: BTreeSet<&str> = entries
        .iter()
        .filter_map(|e| e.db_resource.as_ref())
        .map(|db| db.name.as_str())
        .collect();
    names
        .into_iter()
        .filter_map(|name| {
            let usage = crate::resource::fd_usage(name)?;
            let holders: Vec<&Entry> = entries
                .iter()
                .filter(|e| {
                    e.db_name.is_some() && e.db_resource.as_ref().is_some_and(|db| db.name == name)
                })
                .collect();
            let orphaned = holders.iter().filter(|e| e.is_orphaned()).count();
            let stopped = holders
                .iter()
                .filter(|e| !e.is_orphaned() && !e.is_running())
                .count();
            Some(fd_verdict(name, usage.open, usage.limit, orphaned, stopped))
        })
        .collect()
}

fn fd_verdict(name: &str, open: u64, limit: u64, orphaned: usize, stopped: usize) -> Verdict {
    let at_least = |percent: u64| open.saturating_mul(100) >= limit.saturating_mul(percent);
    let what = format!(
        "datastore {name}: {} of {} fds open ({}%)",
        grouped(open),
        grouped(limit),
        open.saturating_mul(100) / limit.max(1)
    );
    if !at_least(50) {
        return Verdict::Ok(what);
    }
    let what = format!(
        "{what}; {orphaned} orphaned and {stopped} stopped instance{} hold databases on it, and mongod aborts on the first open past the limit",
        if orphaned + stopped == 1 { "" } else { "s" }
    );
    if at_least(80) {
        Verdict::Fail {
            what,
            fix: FD_CURE.to_string(),
        }
    } else {
        Verdict::Warn(format!("{what} — {FD_CURE}"))
    }
}

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn orphans(entries: &[Entry]) -> Verdict {
    let gone: Vec<&str> = entries
        .iter()
        .filter(|e| e.is_orphaned())
        .map(|e| e.slug.as_str())
        .collect();
    if gone.is_empty() {
        return Verdict::Ok("no orphaned instances".to_string());
    }
    Verdict::Fail {
        what: format!(
            "{} orphaned instance{}: {} — their worktrees are gone or no longer git worktrees, and their ports stay reserved",
            gone.len(),
            if gone.len() == 1 { "" } else { "s" },
            some_of(&gone)
        ),
        fix: "grove prune".to_string(),
    }
}

/// Blocks the registry has promised away. Stopped instances keep theirs, so a machine
/// that never removes worktrees fills the range with nothing running, and `up` then
/// fails for everyone.
fn port_blocks(entries: &[Entry]) -> Verdict {
    let range = ports::range();
    let pressure = ports::Pressure::of(&range, entries);
    let what = format!(
        "{} of {} port blocks reserved ({}%) in {range:?}: {}",
        pressure.held(),
        pressure.blocks,
        pressure.percent(),
        pressure.holders()
    );
    if pressure.held() >= usize::from(pressure.blocks) {
        Verdict::Fail {
            what: format!("{what} — grove up cannot allocate"),
            fix: ports::CURE.to_string(),
        }
    } else if pressure.percent() >= 80 {
        Verdict::Warn(format!(
            "{what}; stopped instances keep their block — {}",
            ports::CURE
        ))
    } else {
        Verdict::Ok(what)
    }
}

/// Free space on the volume the caller is standing on, alongside what grove's own
/// instances hold there. Load says nothing about disk, and a full disk is the other way a
/// crowd costs someone.
fn disk(cwd: &Path, entries: &[Entry]) -> Verdict {
    let held: u64 = entries
        .iter()
        .filter(|e| !e.is_orphaned())
        .filter_map(|e| e.disk_bytes)
        .sum();
    let unmeasured = entries
        .iter()
        .filter(|e| !e.is_orphaned() && e.disk_bytes.is_none())
        .count();
    let Some((total, free)) = df(cwd) else {
        let mut what = format!(
            "could not read free space for {}; grove's instances hold {} in dependencies",
            cwd.display(),
            human_size(held)
        );
        if unmeasured > 0 {
            what.push_str(&format!(", {unmeasured} unmeasured (grove up --footprint)"));
        }
        return Verdict::Warn(what);
    };
    let percent = (free * 100).checked_div(total).unwrap_or(100);
    let mut what = format!(
        "{} free of {} ({percent}%) on the volume holding {}; instances hold {} in private dependencies",
        human_size(free),
        human_size(total),
        cwd.display(),
        human_size(held)
    );
    if unmeasured > 0 {
        what.push_str(&format!(", {unmeasured} unmeasured (grove up --footprint)"));
    }
    what.push_str("; store size not measured");
    if percent < 10 {
        Verdict::Fail {
            what,
            fix: "git worktree remove finished worktrees, then grove prune; grove ls shows what each instance holds".to_string(),
        }
    } else if percent < 20 {
        Verdict::Warn(what)
    } else {
        Verdict::Ok(what)
    }
}

/// (total, free) in bytes from `df -kP`, the one output shape both platforms share.
fn df(path: &Path) -> Option<(u64, u64)> {
    let out = Command::new("df").arg("-kP").arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    let total: u64 = fields.get(1)?.parse().ok()?;
    let free: u64 = fields.get(3)?.parse().ok()?;
    Some((total * 1024, free * 1024))
}

fn idle(entries: &[Entry], now: u64, activity: &crate::top::Activity) -> Result<Verdict> {
    let window = crate::instance::parse_duration(IDLE_WINDOW)?.as_secs();
    let mut stale: Vec<(String, u64)> = entries
        .iter()
        .filter(|e| e.is_running())
        .filter_map(|e| Some((e.slug.clone(), e.effective_idle(now, activity)?)))
        .filter(|(_, age)| *age >= window)
        .collect();
    stale.sort_by_key(|(_, age)| std::cmp::Reverse(*age));
    if stale.is_empty() {
        return Ok(Verdict::Ok(format!(
            "no running instance idle over {IDLE_WINDOW}"
        )));
    }
    let named: Vec<String> = stale
        .iter()
        .map(|(slug, age)| format!("{slug} ({})", human_age(*age)))
        .collect();
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    Ok(Verdict::Warn(format!(
        "{} running instance{} idle over {IDLE_WINDOW}: {}; grove down --idle {IDLE_WINDOW} stops them, keeping their ports",
        stale.len(),
        if stale.len() == 1 { "" } else { "s" },
        some_of(&named)
    )))
}

fn store_state(entries: &[Entry]) -> Result<Vec<Verdict>> {
    let dir = store::dir()?;
    let count = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
    let referenced: HashSet<String> = entries
        .iter()
        .filter(|e| !e.is_orphaned())
        .flat_map(|e| e.cache_keys.values().cloned())
        .collect();
    let stray = store::unreferenced(&dir, &referenced)
        .with_context(|| format!("reading the store at {}", dir.display()))?;
    let mut verdicts = vec![Verdict::Ok(format!(
        "store holds {count} {} at {}",
        if count == 1 { "entry" } else { "entries" },
        dir.display()
    ))];
    if !stray.is_empty() {
        verdicts.push(Verdict::Warn(format!(
            "{} store {} no worktree references; grove prune removes them",
            stray.len(),
            if stray.len() == 1 { "entry" } else { "entries" }
        )));
    }
    Ok(verdicts)
}

/// Worktrees of the repo the caller is standing in that never ran `grove up`. They hold
/// whatever was installed by hand, which nothing in this report can see or share.
/// Skipped outside a repository, since there is no repo to ask.
fn unmanaged(cwd: &Path, entries: &[Entry]) -> Option<Verdict> {
    let resolved = crate::resolve::resolve(cwd).ok()?;
    let out = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(&resolved.main_worktree)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let known: HashSet<&Path> = entries.iter().map(|e| e.worktree.as_path()).collect();
    let listed = String::from_utf8_lossy(&out.stdout);
    let strangers: Vec<PathBuf> = listed
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|p| *p != resolved.main_worktree && p.exists() && !known.contains(p.as_path()))
        .collect();
    let main = resolved.main_worktree.display();
    Some(if strangers.is_empty() {
        Verdict::Ok(format!("every worktree of {main} has a grove instance"))
    } else {
        Verdict::Warn(format!(
            "{} worktree{} of {main} never ran grove up, so nothing here sees what they hold",
            strangers.len(),
            if strangers.len() == 1 { "" } else { "s" }
        ))
    })
}

/// A git lock older than this was left by a process that died: git holds these for
/// seconds, and maintenance for minutes at most.
const STALE_LOCK: Duration = Duration::from_secs(24 * 3600);

/// Locks that, once orphaned, stop git maintenance or every ref update in the repo.
const GIT_LOCKS: [&str; 3] = ["objects/maintenance.lock", "packed-refs.lock", "index.lock"];

/// The shared git dir behind each registered instance, once per repo. Instances are
/// grouped by the repo their `instance_dir` names before git is asked, so a repo with
/// hundreds of worktrees costs one `git rev-parse`, not hundreds.
fn git_common_dirs(entries: &[Entry]) -> Vec<PathBuf> {
    let mut repos: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
    for entry in entries {
        let repo = entry
            .instance_dir
            .as_deref()
            .and_then(Path::parent)
            .unwrap_or(&entry.worktree);
        repos.entry(repo).or_default().push(&entry.worktree);
    }
    let mut commons: Vec<PathBuf> = repos
        .values()
        .filter_map(|worktrees| worktrees.iter().find_map(|w| git_common_dir(w)))
        .collect();
    commons.sort();
    commons.dedup();
    commons
}

fn git_common_dir(worktree: &Path) -> Option<PathBuf> {
    if !worktree.is_dir() {
        return None;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let common = String::from_utf8(out.stdout).ok()?;
    Some(PathBuf::from(common.trim()))
}

/// The command that repairs a repo whose maintenance stalled, addressed the way a reader
/// would type it: from the main worktree, or by git dir for a bare repo.
fn maintenance_fix(common: &Path) -> String {
    let target = match common.parent() {
        Some(repo) if common.file_name().is_some_and(|n| n == ".git") => {
            format!("-C {}", repo.display())
        }
        _ => format!("--git-dir={}", common.display()),
    };
    format!("git {target} maintenance run --task=loose-objects --task=incremental-repack")
}

/// Locks under `common` older than [`STALE_LOCK`] at `now`. A lock left by a crashed
/// `git maintenance` silently skips every later run, and nothing else in git says so:
/// the repo just slows until fetches time out and ref updates fail.
fn stale_git_locks(common: &Path, now: SystemTime) -> Vec<Verdict> {
    GIT_LOCKS
        .iter()
        .filter_map(|lock| {
            let path = common.join(lock);
            let modified = std::fs::symlink_metadata(&path).ok()?.modified().ok()?;
            let age = now.duration_since(modified).ok()?;
            (age > STALE_LOCK).then(|| {
                Verdict::Warn(format!(
                    "stale git lock {} ({} old), git maintenance and ref updates are blocked behind it; fix: rm {}, then {}",
                    path.display(),
                    human_age(age.as_secs()),
                    path.display(),
                    maintenance_fix(common)
                ))
            })
        })
        .collect()
}

/// Loose objects and packs from `git count-objects -v`.
fn parse_count_objects(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        text.lines().find_map(|l| {
            l.strip_prefix(name)?
                .strip_prefix(": ")?
                .trim()
                .parse()
                .ok()
        })
    };
    Some((field("count")?, field("packs")?))
}

/// Loose objects and packs past what a maintained repo ever holds: the symptom of a
/// maintenance that stopped for some reason other than a lock.
fn stalled_maintenance(common: &Path, loose: u64, packs: u64) -> Option<Verdict> {
    (loose > 50_000 || packs > 100).then(|| {
        Verdict::Warn(format!(
            "git maintenance looks stalled in {}: {loose} loose objects, {packs} packs; fix: {}",
            common.display(),
            maintenance_fix(common)
        ))
    })
}

fn git_maintenance(commons: &[PathBuf], now: SystemTime) -> Vec<Verdict> {
    let mut verdicts: Vec<Verdict> = Vec::new();
    for common in commons {
        verdicts.extend(stale_git_locks(common, now));
        let counted = Command::new("git")
            .arg(format!("--git-dir={}", common.display()))
            .args(["count-objects", "-v"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_count_objects(&String::from_utf8_lossy(&o.stdout)));
        if let Some((loose, packs)) = counted {
            verdicts.extend(stalled_maintenance(common, loose, packs));
        }
    }
    if verdicts.is_empty() && !commons.is_empty() {
        verdicts.push(Verdict::Ok(format!(
            "no stale git locks or stalled maintenance across {} repo{}",
            commons.len(),
            if commons.len() == 1 { "" } else { "s" }
        )));
    }
    verdicts
}

/// Memory availability and swap usage, with the kernel pressure level on macOS.
pub struct Memory {
    pub free_percent: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    /// macOS reports 1 (normal), 2 (warning), or 4 (critical). Linux has no value here.
    pub pressure_level: Option<u32>,
}

/// Real memory pressure is not something a test can arrange, and a host that is itself out
/// of swap would fail every `health` test. Same kind of seam as `GROVE_LOAD`: deliberately
/// undocumented, and unset on any real machine.
fn env_percent(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

impl Memory {
    /// Either variable forces the reading; the one left unset defaults to a healthy value.
    /// Swap is reported against a fixed 100 GiB so the percentage reads straight off.
    fn from_overrides(free_percent: Option<u64>, swap_used_percent: Option<u64>) -> Option<Memory> {
        if free_percent.is_none() && swap_used_percent.is_none() {
            return None;
        }
        const GIB: u64 = 1024 * 1024 * 1024;
        Some(Memory {
            free_percent: free_percent.unwrap_or(50).min(100),
            swap_used: swap_used_percent.unwrap_or(0).min(100) * GIB,
            swap_total: 100 * GIB,
            pressure_level: None,
        })
    }

    pub fn sample() -> Option<Memory> {
        if let Some(forced) = Memory::from_overrides(
            env_percent("GROVE_MEMORY_FREE_PCT"),
            env_percent("GROVE_SWAP_USED_PCT"),
        ) {
            return Some(forced);
        }
        if cfg!(target_os = "macos") {
            let pressure = Command::new("memory_pressure").output().ok()?;
            let swap = Command::new("sysctl").arg("vm.swapusage").output().ok()?;
            let level = Command::new("sysctl")
                .args(["-n", "kern.memorystatus_vm_pressure_level"])
                .output()
                .ok()?;
            Memory::from_macos(
                &String::from_utf8_lossy(&pressure.stdout),
                &String::from_utf8_lossy(&swap.stdout),
                &String::from_utf8_lossy(&level.stdout),
            )
        } else {
            Memory::from_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
        }
    }

    /// `memory_pressure`'s last line and `sysctl vm.swapusage`, as printed.
    pub fn from_macos(pressure: &str, swap: &str, level: &str) -> Option<Memory> {
        let pressure_level = match level.trim().parse().ok()? {
            level @ (1 | 2 | 4) => level,
            _ => return None,
        };
        let free_percent = pressure
            .lines()
            .find_map(|l| l.strip_prefix("System-wide memory free percentage:"))?
            .trim()
            .trim_end_matches('%')
            .parse()
            .ok()?;
        let field = |name: &str| -> Option<u64> {
            let rest = swap.split(&format!("{name} = ")).nth(1)?;
            let token = rest.split_whitespace().next()?;
            let (number, unit) = token.split_at(token.len() - 1);
            let scale: f64 = match unit {
                "K" => 1024.0,
                "M" => 1024.0 * 1024.0,
                "G" => 1024.0 * 1024.0 * 1024.0,
                _ => return None,
            };
            Some((number.parse::<f64>().ok()? * scale) as u64)
        };
        Some(Memory {
            free_percent,
            swap_used: field("used")?,
            swap_total: field("total")?,
            pressure_level: Some(pressure_level),
        })
    }

    /// `/proc/meminfo`. MemAvailable rather than MemFree, for the same reason as above.
    pub fn from_meminfo(text: &str) -> Option<Memory> {
        let kb = |name: &str| -> Option<u64> {
            text.lines()
                .find_map(|l| l.strip_prefix(name))?
                .trim()
                .trim_start_matches(':')
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        };
        let total = kb("MemTotal")?;
        let available = kb("MemAvailable")?;
        let swap_total = kb("SwapTotal")?;
        let swap_free = kb("SwapFree")?;
        Some(Memory {
            free_percent: (available * 100).checked_div(total)?,
            swap_used: swap_total.saturating_sub(swap_free) * 1024,
            swap_total: swap_total * 1024,
            pressure_level: None,
        })
    }

    fn swap_percent(&self) -> Option<u64> {
        (self.swap_used * 100).checked_div(self.swap_total)
    }

    /// macOS uses kernel pressure because its allocated swap can grow.
    /// Linux uses its configured swap capacity, or available memory without swap.
    pub fn exhausted(&self) -> bool {
        if let Some(level) = self.pressure_level {
            return level == 4;
        }
        match self.swap_percent() {
            Some(used) => used >= 90,
            None => self.free_percent < 5,
        }
    }

    fn strained(&self) -> bool {
        if let Some(level) = self.pressure_level {
            return level >= 2;
        }
        self.swap_percent().is_some_and(|used| used >= 70) || self.free_percent < 10
    }
}

fn memory() -> Verdict {
    let Some(m) = Memory::sample() else {
        return Verdict::Warn("could not read memory and swap on this platform".to_string());
    };
    let what = format!(
        "memory {}% free, swap {} of {} used",
        m.free_percent,
        human_size(m.swap_used),
        human_size(m.swap_total)
    );
    if m.exhausted() {
        Verdict::Fail {
            what: format!("{what} — memory pressure is critical"),
            fix:
                "grove down --idle 2h   # idle dev servers with file watchers are the usual weight"
                    .to_string(),
        }
    } else if m.strained() {
        Verdict::Warn(what)
    } else {
        Verdict::Ok(what)
    }
}

fn machine(entries: &[Entry]) -> Verdict {
    let running = entries.iter().filter(|e| e.is_running()).count();
    let load = load::sample();
    let headline = match &load {
        Some(l) => format!(
            "load {:.1} on {} cores, {running} instances running",
            l.one, l.cores
        ),
        None => format!("{running} instances running"),
    };
    if load::should_warn(load.as_ref(), running) {
        Verdict::Warn(format!(
            "{headline} — oversubscribed; grove ls names what to stop"
        ))
    } else {
        Verdict::Ok(headline)
    }
}

/// The first few names and a count for the rest: a report is read at a glance, and a
/// line of forty slugs is a line nobody reads.
fn some_of(names: &[&str]) -> String {
    const SHOWN: usize = 6;
    if names.len() <= SHOWN {
        return names.join(", ");
    }
    format!(
        "{}, and {} more",
        names[..SHOWN].join(", "),
        names.len() - SHOWN
    )
}

/// The same findings for an agent deciding in code: level, what, and the fix where
/// there is one.
pub fn json(verdicts: &[Verdict]) -> serde_json::Value {
    let findings: Vec<serde_json::Value> = verdicts
        .iter()
        .map(|v| match v {
            Verdict::Ok(what) => serde_json::json!({ "level": "ok", "what": what, "fix": null }),
            Verdict::Warn(what) => {
                serde_json::json!({ "level": "warn", "what": what, "fix": null })
            }
            Verdict::Fail { what, fix } => {
                serde_json::json!({ "level": "fail", "what": what, "fix": fix })
            }
        })
        .collect();
    serde_json::Value::Array(findings)
}

#[cfg(test)]
mod tests {
    use super::{
        ForwarderKind, Listener, PublishedContainer, fd_verdict, forwarder_kind, forwarder_verdict,
        grouped, parse_docker_ps, running_owner_line,
    };
    use crate::doctor::Verdict;
    use crate::registry::{DbResource, Entry};
    use std::collections::HashSet;
    use std::path::Path;

    #[test]
    fn mongo_fds_below_half_the_limit_are_one_ok_line() {
        let verdict = fd_verdict("mongo", 49, 100, 3, 4);
        assert!(
            matches!(&verdict, Verdict::Ok(text) if text == "datastore mongo: 49 of 100 fds open (49%)"),
            "{verdict:?}"
        );
    }

    #[test]
    fn mongo_fds_warn_from_half_the_limit() {
        assert!(matches!(
            fd_verdict("mongo", 50, 100, 0, 0),
            Verdict::Warn(_)
        ));
        assert!(matches!(
            fd_verdict("mongo", 79, 100, 0, 0),
            Verdict::Warn(_)
        ));
        assert!(matches!(
            fd_verdict("mongo", 31_999, 64_000, 0, 0),
            Verdict::Ok(_)
        ));
        assert!(matches!(
            fd_verdict("mongo", 32_000, 64_000, 0, 0),
            Verdict::Warn(_)
        ));
    }

    #[test]
    fn mongo_fds_fail_from_four_fifths_of_the_limit() {
        assert!(matches!(
            fd_verdict("mongo", 80, 100, 0, 0),
            Verdict::Fail { .. }
        ));
        assert!(matches!(
            fd_verdict("mongo", 51_199, 64_000, 0, 0),
            Verdict::Warn(_)
        ));
        assert!(matches!(
            fd_verdict("mongo", 51_200, 64_000, 0, 0),
            Verdict::Fail { .. }
        ));
    }

    #[test]
    fn mongo_fd_warning_names_numbers_holders_and_fixes_in_order() {
        let text = verdict_text(fd_verdict("mongo", 50_309, 64_000, 433, 650));
        assert!(text.contains("50,309 of 64,000 fds open (78%)"), "{text}");
        assert!(
            text.contains("433 orphaned and 650 stopped instances hold databases"),
            "{text}"
        );
        let prune = text.find("`grove prune --purge`").expect("prune");
        let clean = text.find("`grove clean`").expect("clean");
        let release = text.find("`grove release --stopped`").expect("release");
        assert!(prune < clean && clean < release, "{text}");
    }

    #[test]
    fn fd_counts_are_grouped_by_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(64_000), "64,000");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn memory_overrides_are_absent_unless_one_is_set() {
        assert!(super::Memory::from_overrides(None, None).is_none());
    }

    #[test]
    fn a_forced_reading_defaults_the_other_half_to_healthy() {
        let swapped = super::Memory::from_overrides(None, Some(95)).expect("forced");
        assert!(swapped.exhausted());
        let starved = super::Memory::from_overrides(Some(18), None).expect("forced");
        assert!(!starved.exhausted() && !starved.strained());
        let healthy = super::Memory::from_overrides(Some(50), Some(0)).expect("forced");
        assert!(!healthy.exhausted() && !healthy.strained());
    }

    fn entry_with_datastore() -> Entry {
        let mut entry: Entry = serde_json::from_value(serde_json::json!({
            "worktree": "/tmp/grove-test",
            "slug": "test",
            "ports": {},
            "db_resource": {"name":"mongo", "port":27017}
        }))
        .unwrap();
        entry.db_resource = Some(DbResource {
            name: "mongo".into(),
            port: 27017,
        });
        entry
    }

    fn listener(command: &str) -> Listener {
        Listener {
            pid: 12,
            pgid: 12,
            command: command.into(),
            full_command: command.into(),
        }
    }

    fn published(name: &str, port: u16) -> PublishedContainer {
        PublishedContainer {
            name: name.into(),
            ports: HashSet::from([port]),
        }
    }

    fn verdict_text(verdict: Verdict) -> String {
        match verdict {
            Verdict::Ok(text) | Verdict::Warn(text) => text,
            Verdict::Fail { what, fix } => format!("{what}\n{fix}"),
        }
    }

    #[test]
    fn classifies_supported_forwarders_by_full_command() {
        assert_eq!(
            forwarder_kind("ssh: /Users/me/.colima/ssh.sock [mux]"),
            Some(ForwarderKind::Colima)
        );
        assert_eq!(
            forwarder_kind("/usr/local/bin/docker-proxy --long-args"),
            Some(ForwarderKind::DockerProxy)
        );
        assert_eq!(
            forwarder_kind("ssh -N -L 27017:db:27017 host"),
            Some(ForwarderKind::SshForward)
        );
        assert_eq!(forwarder_kind("/usr/bin/node server.js"), None);
        assert_eq!(
            forwarder_kind("/usr/bin/lima start"),
            Some(ForwarderKind::Lima)
        );
        assert_eq!(forwarder_kind("/usr/bin/sublime server"), None);
    }

    #[test]
    fn parses_docker_published_host_ports() {
        let found = parse_docker_ps(
            "grove-mongo\t0.0.0.0:27017->27017/tcp, [::]:27017->27017/tcp\nweb\t127.0.0.1:8080->80/tcp",
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].ports, HashSet::from([27017]));
        assert_eq!(found[1].ports, HashSet::from([8080]));
    }

    #[test]
    fn forwarder_to_grove_container_is_expected() {
        assert_eq!(
            verdict_text(forwarder_verdict(
                27017,
                &listener("colima"),
                ForwarderKind::Colima,
                &[published("grove-mongo", 27017)],
                &[entry_with_datastore()]
            )),
            "port 27017 is held by colima's forward to grove-mongo; that's expected"
        );
    }

    #[test]
    fn forwarder_to_grove_container_is_expected_with_no_instances() {
        assert_eq!(
            verdict_text(forwarder_verdict(
                27017,
                &listener("ssh: /Users/me/.colima/_lima/colima/ssh.sock [mux]"),
                ForwarderKind::Colima,
                &[published("grove-mongo", 27017)],
                &[]
            )),
            "port 27017 is held by colima's forward to grove-mongo; that's expected"
        );
    }

    #[test]
    fn forwarder_to_foreign_container_warns_with_inspect_hint() {
        assert_eq!(
            verdict_text(forwarder_verdict(
                27017,
                &listener("colima"),
                ForwarderKind::Colima,
                &[published("other-db", 27017)],
                &[]
            )),
            "port 27017 is published by container other-db via colima; inspect: docker ps --filter publish=27017"
        );
    }

    #[test]
    fn unknown_forwarder_never_suggests_kill() {
        let verdict =
            forwarder_verdict(27017, &listener("colima"), ForwarderKind::Colima, &[], &[]);
        let text = verdict_text(verdict);
        assert_eq!(
            text,
            "port 27017 is held by colima's port forward (pid 12); a container behind it, not a stray server; inspect: docker ps --filter publish=27017"
        );
        assert!(!text.contains("kill"));
    }

    #[test]
    fn plain_process_keeps_existing_kill_line() {
        let owner = listener("node server.js");
        assert_eq!(
            format!(
                "kill -TERM -{}   # its process group; no grove handle reaches it",
                owner.pgid
            ),
            "kill -TERM -12   # its process group; no grove handle reaches it"
        );
        assert_eq!(forwarder_kind(&owner.full_command), None);
    }

    #[test]
    fn running_owner_line_names_a_known_owner() {
        assert_eq!(
            running_owner_line(
                "rbp_warm_1",
                Path::new("/home/carlos/mondrio/rbp-warm-1"),
                Some("herdr pane wT:pX"),
            ),
            "rbp_warm_1 running, started by herdr pane wT:pX; worktree /home/carlos/mondrio/rbp-warm-1"
        );
    }

    #[test]
    fn running_owner_line_explains_an_unknown_owner() {
        assert_eq!(
            running_owner_line("rbp_warm_2", Path::new("/tmp/rbp-warm-2"), None),
            "rbp_warm_2 running, unknown owner (started before grove 0.1.51 or outside herdr); worktree /tmp/rbp-warm-2; find out: grove status rbp_warm_2 lists its pids, ps -o pid,ppid,command -p <pid> shows who launched them"
        );
    }
}

#[cfg(test)]
mod git_maintenance_tests {
    use super::{
        git_common_dirs, git_maintenance, parse_count_objects, stale_git_locks, stalled_maintenance,
    };
    use crate::doctor::Verdict;
    use crate::registry::Entry;
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, SystemTime};

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(status.status.success(), "git {args:?}: {status:?}");
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        dir
    }

    /// Writes `common/<lock>` and backdates it by `age` with std's `File::set_modified`.
    fn lock(common: &Path, lock: &str, age: Duration) -> std::path::PathBuf {
        let path = common.join(lock);
        let file = std::fs::File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
        path
    }

    fn entry(worktree: &Path, instance_dir: Option<&Path>) -> Entry {
        serde_json::from_value(serde_json::json!({
            "worktree": worktree,
            "slug": "x",
            "ports": {},
            "instance_dir": instance_dir,
        }))
        .unwrap()
    }

    fn warnings(verdicts: &[Verdict]) -> Vec<&str> {
        verdicts
            .iter()
            .filter_map(|v| match v {
                Verdict::Warn(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    const DAY: Duration = Duration::from_secs(24 * 3600);

    #[test]
    fn no_lock_is_healthy() {
        let repo = repo();
        let common = repo.path().join(".git");
        assert!(stale_git_locks(&common, SystemTime::now()).is_empty());
        let verdicts = git_maintenance(&[common], SystemTime::now());
        assert!(
            matches!(verdicts.as_slice(), [Verdict::Ok(text)] if text.contains("no stale git locks")),
            "{verdicts:?}"
        );
    }

    #[test]
    fn a_fresh_lock_is_a_running_maintenance_not_a_finding() {
        let repo = repo();
        let common = repo.path().join(".git");
        lock(
            &common,
            "objects/maintenance.lock",
            Duration::from_secs(600),
        );
        assert!(stale_git_locks(&common, SystemTime::now()).is_empty());
    }

    #[test]
    fn a_lock_older_than_a_day_names_its_path_age_and_fix() {
        let repo = repo();
        let common = repo.path().join(".git");
        let path = lock(&common, "objects/maintenance.lock", 23 * DAY);
        let verdicts = stale_git_locks(&common, SystemTime::now());
        let [text] = warnings(&verdicts)[..] else {
            panic!("{verdicts:?}")
        };
        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(text.contains("(23d old)"), "{text}");
        assert!(text.contains(&format!("rm {}", path.display())), "{text}");
        assert!(
            text.contains(&format!(
                "git -C {} maintenance run --task=loose-objects --task=incremental-repack",
                repo.path().display()
            )),
            "{text}"
        );
    }

    #[test]
    fn stale_ref_and_index_locks_are_flagged_too() {
        let repo = repo();
        let common = repo.path().join(".git");
        lock(&common, "packed-refs.lock", 2 * DAY);
        lock(&common, "index.lock", 2 * DAY);
        let verdicts = stale_git_locks(&common, SystemTime::now());
        let found = warnings(&verdicts);
        assert_eq!(found.len(), 2, "{verdicts:?}");
        assert!(found[0].contains("packed-refs.lock") && found[1].contains("index.lock"));
    }

    #[test]
    fn worktrees_of_one_repo_share_one_common_dir_and_missing_ones_are_skipped() {
        let repo = repo();
        git(
            repo.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "i",
            ],
        );
        let linked = repo.path().join("linked");
        git(
            repo.path(),
            &["worktree", "add", "-q", linked.to_str().unwrap()],
        );
        let state = tempfile::tempdir().unwrap();
        let instance = state.path().join("repo-key");
        let gone = state.path().join("gone-worktree");
        let entries = [
            entry(&gone, Some(&instance.join("gone"))),
            entry(&linked, Some(&instance.join("linked"))),
            entry(repo.path(), None),
            entry(&state.path().join("also-gone"), None),
        ];
        let commons = git_common_dirs(&entries);
        let expected = repo.path().canonicalize().unwrap().join(".git");
        assert_eq!(commons, vec![expected]);
    }

    #[test]
    fn count_objects_past_the_thresholds_reads_as_stalled() {
        let text = "count: 165000\nsize: 1\nin-pack: 9\npacks: 283\nsize-pack: 1\nprune-packable: 0\ngarbage: 0\nsize-garbage: 0\n";
        assert_eq!(parse_count_objects(text), Some((165_000, 283)));
        let common = Path::new("/r/.git");
        let stalled = stalled_maintenance(common, 165_000, 283).expect("stalled");
        assert!(
            matches!(&stalled, Verdict::Warn(t) if t.starts_with("git maintenance looks stalled") && t.contains("git -C /r maintenance run")),
            "{stalled:?}"
        );
        assert!(stalled_maintenance(common, 50_000, 100).is_none());
    }
}
