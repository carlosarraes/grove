//! Whether a stopped instance's work is finished, so `prune` may forget it while its
//! worktree is still on disk.
//!
//! Only positive evidence counts: every t3 thread naming the worktree is settled, or the
//! branch checked out there has a merged or closed PR and no open one. A worktree no
//! thread names, or a tool that cannot be asked, is never evidence of anything.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::clean::{PrCache, PrState, pr_done};

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    thread_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    settled: bool,
    /// Absent from `t3 thread list` today (`t3 thread show` has it, at ~0.6s a thread);
    /// used as soon as the list carries it.
    #[serde(default)]
    worktree_path: Option<PathBuf>,
}

impl Thread {
    /// A thread still doing or awaiting something. Unknown statuses count as active, so a
    /// status t3 adds later protects the worktree until grove learns what it means.
    fn is_active(&self) -> bool {
        !matches!(
            self.status.as_str(),
            "completed" | "idle" | "error" | "failed" | "interrupted" | "stopped" | "cancelled"
        )
    }
}

/// The threads of one t3 project, keyed by the canonical worktree path they name.
#[derive(Default)]
struct ProjectThreads {
    by_worktree: BTreeMap<PathBuf, Vec<Thread>>,
    /// At least one thread came without a worktree path, so a worktree nobody names may
    /// still belong to a thread grove cannot see.
    unmatched: bool,
}

/// Evidence gathered once per run: one `t3 thread list` per project and one `gh pr list`
/// per repository, however many instances ask.
#[derive(Default)]
pub struct Evidence {
    threads: BTreeMap<PathBuf, Result<ProjectThreads, String>>,
    prs: PrCache,
    prs_by_root: BTreeMap<PathBuf, PrState>,
}

impl Evidence {
    /// Why the work in `worktree` (a linked worktree of the checkout at `root`) is done,
    /// or why it is not known to be.
    pub fn done(&mut self, worktree: &Path, root: &Path) -> Result<String, String> {
        let mut unmatched = false;
        if let Ok(project) = self.threads(root) {
            match project.by_worktree.get(&canonical(worktree)) {
                // Any thread still open on the worktree protects it, whatever its PR says.
                Some(threads) => {
                    if let Some(open) = threads.iter().find(|t| t.is_active() || !t.settled) {
                        let state = if open.is_active() {
                            open.status.as_str()
                        } else {
                            "not settled"
                        };
                        return Err(format!("t3 thread {} {state}", open.thread_id));
                    }
                    return Ok(if threads.len() == 1 {
                        "settled t3 thread".to_owned()
                    } else {
                        format!("{} settled t3 threads", threads.len())
                    });
                }
                None => unmatched = project.unmatched,
            }
        }
        let t3_error = self.threads(root).as_ref().err().cloned();
        pr_done(worktree, self.prs(root)).map_err(|reason| match t3_error {
            Some(error) => format!("{error}; {reason}"),
            None if unmatched => format!("no t3 thread matched; {reason}"),
            None => format!("no t3 thread; {reason}"),
        })
    }

    pub fn prs(&mut self, root: &Path) -> &PrState {
        let prs = &mut self.prs;
        self.prs_by_root
            .entry(root.to_owned())
            .or_insert_with(|| prs.for_root(root))
    }

    /// One line per tool that could not be asked, for stderr. Instances it would have
    /// vouched for are left alone; this says why so few were reclaimed.
    pub fn warnings(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let failed: BTreeSet<&String> = self
            .threads
            .values()
            .filter_map(|r| r.as_ref().err())
            .collect();
        if let Some(first) = failed.first() {
            lines.push(format!(
                "settled t3 threads not checked ({first}); still pruning orphans and merged/closed PRs"
            ));
        }
        if self
            .threads
            .values()
            .any(|r| r.as_ref().is_ok_and(|p| p.unmatched))
        {
            lines.push(
                "t3 thread list does not name worktrees; matching done work by merged/closed PRs"
                    .to_owned(),
            );
        }
        let gh: BTreeSet<&String> = self
            .prs_by_root
            .values()
            .filter_map(|r| r.as_ref().err())
            .collect();
        if let Some(first) = gh.first() {
            lines.push(format!("{first}; merged/closed PRs not checked there"));
        }
        lines.extend(self.prs.summary());
        lines
    }

    fn threads(&mut self, root: &Path) -> &Result<ProjectThreads, String> {
        self.threads
            .entry(root.to_owned())
            .or_insert_with(|| list_threads(root).map(index))
    }
}

fn index(threads: Vec<Thread>) -> ProjectThreads {
    let mut project = ProjectThreads::default();
    for thread in threads {
        match &thread.worktree_path {
            Some(path) => project
                .by_worktree
                .entry(canonical(path))
                .or_default()
                .push(thread),
            None => project.unmatched = true,
        }
    }
    project
}

/// t3 and the registry can spell one directory differently (a symlinked mount, a
/// trailing slash); the resolved path is what both mean.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.components().collect())
}

/// `t3 thread list --project ROOT --json`. `GROVE_T3_THREADS` names a file holding that
/// output, read for every project instead — a test seam like `GROVE_PS_FIXTURE`,
/// deliberately undocumented.
fn list_threads(root: &Path) -> Result<Vec<Thread>, String> {
    if let Some(fixture) = std::env::var_os("GROVE_T3_THREADS").filter(|p| !p.is_empty()) {
        let text =
            std::fs::read_to_string(&fixture).map_err(|e| format!("t3 unavailable ({e})"))?;
        return parse(&text);
    }
    let out = Command::new("t3")
        .args(["thread", "list", "--project"])
        .arg(root)
        .arg("--json")
        .output()
        .map_err(|e| format!("t3 unavailable ({e})"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // A repository t3 has never opened has no threads, which is no evidence either way.
    if stdout.contains("No T3 Code project matches")
        || stderr.contains("No T3 Code project matches")
    {
        return Ok(Vec::new());
    }
    if !out.status.success() {
        return Err(format!("t3 thread list failed: {}", stderr.trim()));
    }
    parse(&stdout)
}

/// The JSON array (or `{ "threads": [...] }`), after any log records t3 printed ahead
/// of it. Log lines like `[warn]` or `[10:32:55]` also start with `[` and are not JSON.
fn parse(text: &str) -> Result<Vec<Thread>, String> {
    let start = json_payload_start(text).ok_or("t3 thread list printed no JSON")?;
    let value: serde_json::Value =
        serde_json::from_str(&text[start..]).map_err(|e| format!("t3 thread list: {e}"))?;
    let items = match &value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(o) => o
            .get("threads")
            .and_then(|t| t.as_array())
            .ok_or("t3 thread list JSON object has no \"threads\" array")?,
        _ => return Err("t3 thread list JSON is not an array or object".to_owned()),
    };
    serde_json::from_value(serde_json::Value::Array(items.clone()))
        .map_err(|e| format!("t3 thread list: {e}"))
}

/// Index of the first JSON value: an array of objects, an empty array, or an object.
/// Skips log lines that happen to begin with `[`.
fn json_payload_start(text: &str) -> Option<usize> {
    let mut offset = 0;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let at = offset + (line.len() - trimmed.len());
        if trimmed.starts_with('{') {
            return Some(at);
        }
        if let Some(rest) = trimmed.strip_prefix('[') {
            let rest = rest.trim_start();
            if rest.is_empty() || rest.starts_with('{') || rest.starts_with(']') {
                return Some(at);
            }
        }
        offset += line.len() + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_lines_before_the_array_are_skipped() {
        let threads = parse(
            "WARN migration divergence\n[{\"threadId\":\"a\",\"status\":\"completed\",\"settled\":true}]\n",
        )
        .unwrap();
        assert_eq!(threads.len(), 1);
        assert!(threads[0].settled && threads[0].worktree_path.is_none());
        assert!(parse("no json here").is_err());
        // t3 on a loaded host prints `[10:32:55] ...` ahead of the array; that is not JSON.
        let threads = parse(
            "[10:32:55] fetching\n[warn] migration\n[{\"threadId\":\"a\",\"settled\":true}]\n",
        )
        .unwrap();
        assert_eq!(threads[0].thread_id, "a");
        let wrapped = parse("{\"threads\":[{\"threadId\":\"b\",\"settled\":true}]}").unwrap();
        assert_eq!(wrapped[0].thread_id, "b");
        assert!(parse("[10:32:55] only a log line").is_err());
    }

    #[test]
    fn only_finished_statuses_are_inactive() {
        let thread = |status: &str| Thread {
            thread_id: "t".into(),
            status: status.into(),
            settled: true,
            worktree_path: None,
        };
        assert!(!thread("completed").is_active());
        assert!(thread("running").is_active());
        assert!(thread("waiting").is_active());
        assert!(thread("something-new").is_active());
    }
}
