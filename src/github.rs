//! Pull request state from GitHub: paged GraphQL queries through `gh`, retried when
//! GitHub fails transiently, and an on-disk copy per repository for when it stays down.
//!
//! Pages are ordered by `updatedAt`, newest first. That lets a run with a recent copy on
//! disk stop paging at the newest change the copy already holds, and makes a retry after
//! a failure on page 30 redo page 30 only.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::clean::Pr;

const ATTEMPTS: u32 = 4;
const RETRY_BUDGET: Duration = Duration::from_secs(30);
const MAX_PRS: usize = 4000;
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

const QUERY: &str = "query($owner: String!, $name: String!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 100, after: $cursor, states: [OPEN, MERGED, CLOSED],
                 orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes { number state headRefName headRefOid isCrossRepository updatedAt }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

/// What one repository's lookup produced, and how.
pub struct Outcome {
    pub prs: std::result::Result<Vec<Pr>, String>,
    /// How many requests were repeated after a transient failure.
    pub retries: u32,
    /// Set when GitHub stayed unavailable and `prs` came from the on-disk copy.
    pub cached_age: Option<Duration>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Snapshot {
    /// Unix seconds, by the local clock, when the fetch that wrote this began.
    fetched_at: u64,
    /// The newest `updatedAt` GitHub reported, by GitHub's clock; the next fetch pages
    /// down to it and no further.
    #[serde(default)]
    watermark: Option<String>,
    prs: Vec<Pr>,
}

#[derive(Debug, PartialEq)]
enum Failure {
    /// Worth asking again: a 5xx, a timeout, a reset connection, a rate limit.
    Transient(String),
    Fatal(String),
}

impl Failure {
    fn message(self) -> String {
        match self {
            Failure::Transient(reason) => format!("gh failed: {reason}"),
            Failure::Fatal(message) => message,
        }
    }
}

/// Every PR of `repo` (`owner/name`), or why they are unknown. Retry and cache notices go
/// to stderr as they happen.
pub fn pull_requests(repo: &str) -> Outcome {
    let started = unix_now();
    let fresh = read_snapshot(repo).filter(|(_, age)| *age <= max_age());
    let since = fresh.as_ref().and_then(|(s, _)| s.watermark.clone());
    let mut retries = 0;
    match fetch(repo, since.as_deref(), &mut retries) {
        Ok((fetched, newest)) => {
            let prs = match fresh {
                Some((snapshot, _)) if since.is_some() => merge(snapshot.prs, fetched),
                _ => fetched,
            };
            let snapshot = Snapshot {
                fetched_at: started,
                watermark: newest.or(since),
                prs,
            };
            if let Err(error) = write_snapshot(repo, &snapshot) {
                eprintln!("grove clean: cannot cache PR state for {repo}: {error:#}");
            }
            Outcome {
                prs: Ok(snapshot.prs),
                retries,
                cached_age: None,
            }
        }
        Err(Failure::Transient(reason)) if fresh.is_some() => {
            let (snapshot, age) = fresh.unwrap();
            eprintln!(
                "grove clean: GitHub unavailable for {repo} ({reason}); using PR state cached {} ago",
                human_age(age)
            );
            Outcome {
                prs: Ok(snapshot.prs),
                retries,
                cached_age: Some(age),
            }
        }
        Err(failure) => Outcome {
            prs: Err(failure.message()),
            retries,
            cached_age: None,
        },
    }
}

/// PRs updated at or after `since` (all of them, up to `MAX_PRS`, without it), and the
/// newest `updatedAt` seen.
fn fetch(
    repo: &str,
    since: Option<&str>,
    retries: &mut u32,
) -> std::result::Result<(Vec<Pr>, Option<String>), Failure> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Node {
        #[serde(flatten)]
        pr: Pr,
        updated_at: String,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PageInfo {
        has_next_page: bool,
        end_cursor: Option<String>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Connection {
        nodes: Vec<Node>,
        page_info: PageInfo,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Repository {
        pull_requests: Connection,
    }
    #[derive(serde::Deserialize)]
    struct Data {
        repository: Repository,
    }
    #[derive(serde::Deserialize)]
    struct Response {
        data: Data,
    }

    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| Failure::Fatal(format!("not a GitHub repository: {repo}")))?;
    let mut slept = Duration::ZERO;
    let (mut prs, mut newest, mut cursor) = (Vec::new(), None, None::<String>);
    loop {
        let stdout = with_retries(repo, retries, &mut slept, || {
            let mut command = Command::new("gh");
            command
                .args(["api", "graphql", "-f"])
                .arg(format!("query={QUERY}"))
                .args([
                    "-f",
                    &format!("owner={owner}"),
                    "-f",
                    &format!("name={name}"),
                ]);
            if let Some(cursor) = &cursor {
                command.args(["-f", &format!("cursor={cursor}")]);
            }
            let out = command
                .output()
                .map_err(|e| Failure::Fatal(format!("gh unavailable ({e})")))?;
            if out.status.success() {
                Ok(out.stdout)
            } else {
                Err(classify(&String::from_utf8_lossy(&out.stderr)))
            }
        })?;
        let page: Response = serde_json::from_slice(&stdout)
            .map_err(|e| Failure::Fatal(format!("unexpected gh output ({e})")))?;
        let connection = page.data.repository.pull_requests;
        let mut done = !connection.page_info.has_next_page;
        for node in connection.nodes {
            if since.is_some_and(|since| node.updated_at.as_str() < since) {
                done = true;
                break;
            }
            newest.get_or_insert_with(|| node.updated_at.clone());
            prs.push(node.pr);
        }
        if done || prs.len() >= MAX_PRS {
            return Ok((prs, newest));
        }
        cursor = connection.page_info.end_cursor;
    }
}

fn with_retries<T>(
    repo: &str,
    retries: &mut u32,
    slept: &mut Duration,
    mut call: impl FnMut() -> std::result::Result<T, Failure>,
) -> std::result::Result<T, Failure> {
    for attempt in 1.. {
        match call() {
            Err(Failure::Transient(reason)) if attempt < ATTEMPTS => {
                let delay = backoff(attempt);
                if *slept + delay > RETRY_BUDGET {
                    return Err(Failure::Transient(reason));
                }
                eprintln!(
                    "grove clean: gh pr list for {repo} failed ({reason}), retry {attempt}/{} in {:.1}s",
                    ATTEMPTS - 1,
                    delay.as_secs_f64()
                );
                std::thread::sleep(delay);
                *slept += delay;
                *retries += 1;
            }
            result => return result,
        }
    }
    unreachable!("the retry loop always returns")
}

/// 2s, 4s, 8s, each plus up to a quarter more so concurrent runs spread out.
/// `GROVE_GH_RETRY_BASE_MS` shrinks the base for tests; deliberately undocumented.
fn backoff(attempt: u32) -> Duration {
    let base = std::env::var("GROVE_GH_RETRY_BASE_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .unwrap_or(2000u64);
    let delay = base << (attempt - 1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    Duration::from_millis(delay + nanos % (delay / 4 + 1))
}

fn classify(stderr: &str) -> Failure {
    let lower = stderr.to_lowercase();
    let status = http_status(stderr);
    if status == Some(401)
        || ["bad credentials", "gh auth login", "authentication"]
            .iter()
            .any(|s| lower.contains(s))
    {
        return Failure::Fatal("gh authentication failed".to_owned());
    }
    let reason = match status {
        Some(code) => format!("HTTP {code}"),
        None => {
            let line = stderr.trim().lines().next().unwrap_or("no output");
            line.chars().take(80).collect()
        }
    };
    let transient = status.is_some_and(|code| code == 429 || (500..600).contains(&code))
        || [
            "gateway timeout",
            "bad gateway",
            "service unavailable",
            "timeout",
            "timed out",
            "connection reset",
            "rate limit",
        ]
        .iter()
        .any(|s| lower.contains(s));
    if transient {
        Failure::Transient(reason)
    } else {
        Failure::Fatal(format!("gh failed: {}", stderr.trim()))
    }
}

/// The status in gh's `HTTP 504: Gateway Timeout (...)`.
fn http_status(stderr: &str) -> Option<u16> {
    stderr.match_indices("HTTP ").find_map(|(at, _)| {
        let digits = stderr.get(at + 5..at + 8)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse().ok())?
    })
}

/// `fetched` replaces the cached entry of every PR it names.
fn merge(cached: Vec<Pr>, fetched: Vec<Pr>) -> Vec<Pr> {
    let mut by_number: BTreeMap<u64, Pr> = cached.into_iter().map(|p| (p.number, p)).collect();
    by_number.extend(fetched.into_iter().map(|p| (p.number, p)));
    by_number.into_values().rev().collect()
}

fn max_age() -> Duration {
    match std::env::var("GROVE_PR_CACHE_MAX_AGE") {
        Ok(text) if !text.trim().is_empty() => crate::instance::parse_duration(&text)
            .unwrap_or_else(|error| {
                eprintln!("grove clean: ignoring GROVE_PR_CACHE_MAX_AGE ({error:#})");
                DEFAULT_MAX_AGE
            }),
        _ => DEFAULT_MAX_AGE,
    }
}

fn cache_path(repo: &str) -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CACHE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".cache"),
    };
    Ok(base
        .join("grove/prs")
        .join(format!("{}.json", repo.replace('/', "__"))))
}

/// The copy on disk and its age. A missing, unreadable or future-dated copy is none.
fn read_snapshot(repo: &str) -> Option<(Snapshot, Duration)> {
    let text = std::fs::read(cache_path(repo).ok()?).ok()?;
    let snapshot: Snapshot = serde_json::from_slice(&text).ok()?;
    let age = unix_now().checked_sub(snapshot.fetched_at)?;
    Some((snapshot, Duration::from_secs(age)))
}

fn write_snapshot(repo: &str, snapshot: &Snapshot) -> Result<()> {
    let path = cache_path(repo)?;
    let dir = path.parent().context("cache path has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let temporary = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap().to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&temporary, serde_json::to_vec(snapshot)?)
        .with_context(|| format!("write {}", temporary.display()))?;
    std::fs::rename(&temporary, &path).with_context(|| format!("replace {}", path.display()))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn human_age(age: Duration) -> String {
    let secs = age.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_transient_auth_and_other_failures() {
        assert_eq!(
            classify("gh: HTTP 504: Gateway Timeout (https://api.github.com/graphql)"),
            Failure::Transient("HTTP 504".into())
        );
        assert_eq!(
            classify("HTTP 429: too many requests"),
            Failure::Transient("HTTP 429".into())
        );
        assert!(matches!(
            classify("You have exceeded a secondary rate limit"),
            Failure::Transient(_)
        ));
        assert!(matches!(
            classify("read tcp: connection reset by peer"),
            Failure::Transient(_)
        ));
        assert_eq!(
            classify("HTTP 401: Bad credentials (https://api.github.com/graphql)"),
            Failure::Fatal("gh authentication failed".into())
        );
        assert_eq!(
            classify("To get started with GitHub CLI, please run:  gh auth login"),
            Failure::Fatal("gh authentication failed".into())
        );
        assert!(matches!(
            classify("GraphQL: Could not resolve to a Repository with the name 'a/b'."),
            Failure::Fatal(_)
        ));
        assert!(matches!(classify("HTTP 404: Not Found"), Failure::Fatal(_)));
    }

    #[test]
    fn newer_fetches_replace_cached_prs_by_number() {
        let pr = |number: u64, state: &str| -> Pr {
            serde_json::from_value(serde_json::json!({"number":number,"state":state,"headRefName":"b","headRefOid":"0"})).unwrap()
        };
        let merged = merge(
            vec![pr(1, "OPEN"), pr(2, "MERGED")],
            vec![pr(1, "MERGED"), pr(3, "OPEN")],
        );
        let states: Vec<_> = merged
            .iter()
            .map(|p| (p.number, p.state.as_str()))
            .collect();
        assert_eq!(states, [(3, "OPEN"), (2, "MERGED"), (1, "MERGED")]);
    }
}
