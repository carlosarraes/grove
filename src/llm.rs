//! Agent-facing schema reference, emitted by `grove --llm`.
//!
//! The examples here are parsed by the test suite against the same structs that read a
//! real `.grove.toml`, so this file cannot document a config grove would reject.

/// A worked `.grove.toml` for a Vite + FastAPI + MongoDB repo.
pub const EXAMPLE: &str = r#"version = 1

# Port names this repo needs. grove assigns the numbers and exposes them to every
# template below as {{ port.<name> }}.
[ports]
names = ["frontend", "backend"]

# Each [[secrets]] block copies one env file from the MAIN checkout into this worktree,
# then overrides the listed keys. The main checkout is the source because a worktree
# never inherits gitignored files -- that is the whole point.
[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

# CORS_ORIGINS is an exact-match list, so it has to name THIS instance's frontend
# port. Any auth callback URL needs the same treatment, for the same reason.
[secrets.set]
CORS_ORIGINS = "http://{{ host.public }}:{{ port.frontend }}"
MONGODB_URI = "mongodb://localhost:27017/?directConnection=true&replicaSet=rs0"
MONGODB_DATABASE = "{{ db.name }}"
ENVIRONMENT = "development"
DEBUG = "True"
AUTH_REDIRECT_URI = "http://{{ host.public }}:{{ port.frontend }}/auth/callback"

[[secrets]]
from = "frontend/.env.local"
into = "frontend/.env.local"

# Both pointers must be set. VITE_API_URL is what the browser fetches; VITE_PROXY_TARGET
# is what the dev server proxies /auth and /api to. Each falls back to a hardcoded
# localhost:8000, so missing either one silently drives another instance's backend.
[secrets.set]
VITE_API_URL = "http://{{ host.public }}:{{ port.backend }}"
VITE_PROXY_TARGET = "http://localhost:{{ port.backend }}"

# One container shared by every instance. grove probes the port first and reuses
# whatever already answers, so a Mongo from Docker, from a VM, or forwarded over SSH all
# work without changing this block. Instances are isolated by database name.
# Containers grove starts use --ulimit nofile=262144:262144 and cap their log at
# 100m x 3. `args` below belong to mongod and follow the image; they are not Docker
# flags.
[[resource]]
name = "mongo"
kind = "docker-shared"
image = "mongo:8.0.30"
args = ["--replSet", "rs0"]
port = 27017
init = "try { const r = rs.initiate(); if (r.ok !== 1) throw r; } catch (e) { if (e.code !== 23) { printjson(e); quit(1); } }"
db_name = "app_{{ slug }}"

[[service]]
name = "backend"
cwd = "backend"
setup = "uv sync"
command = "uv run uvicorn src.main:app --reload --host {{ host.bind }} --port {{ port.backend }}"
ready = { http = "http://localhost:{{ port.backend }}/openapi.json", timeout = "180s" }

# --strictPort matters: without it Vite drifts to the next free port on collision, and
# the backend's CORS_ORIGINS -- an exact-match list -- stops matching.
[[service]]
name = "frontend"
cwd = "frontend"
setup = "npm ci"
command = "npm run dev -- --port {{ port.frontend }} --strictPort"
ready = { http = "http://localhost:{{ port.frontend }}/", timeout = "180s" }

# Only the first worktree on this lockfile pays for the install. Warm restores use
# write-isolated macOS directory clones in seconds; Linux uses per-file hardlinks.
[service.cache]
path = "node_modules"
key = ["package-lock.json"]

# A fresh per-instance database is empty, so any route that looks up a tenant or
# account answers 403 or 404 -- and the error names authentication, not missing data,
# which sends you looking in the wrong place. Seed it here once, rather than in every
# agent's prompt. `grove seed --force` re-runs this to reset a dirtied instance.
[[seed]]
name = "account"
cwd = "backend"
command = "uv run python -m tests.seed"
"#;

pub fn reference() -> String {
    format!(
        r#"# grove

Each git worktree gets its own running instance of the repo: its own ports, its own env
files, its own database. Agents work in parallel without colliding and without copying
configuration by hand.

## Authoring .grove.toml

Write it at the worktree root and commit it. It is checked in, so every later agent in
every worktree just runs `grove up`. A worktree without a copy falls back to the main
checkout's, so a repo that keeps the file untracked needs only the one in the main checkout.

### Template variables

Any string value in [secrets.set], [[resource]].db_name, [[service]].command, and
[[service]].ready.http is a template. Available:

  {{{{ slug }}}}           this instance's name, [a-z0-9_], from the worktree directory
  {{{{ port.<name> }}}}    a port from [ports].names, assigned by grove
  {{{{ db.name }}}}        this instance's database, from [[resource]].db_name
  {{{{ main_worktree }}}}  absolute path of the main checkout
  {{{{ host.public }}}}    localhost normally; the selected LAN host when exposed
  {{{{ host.bind }}}}      127.0.0.1 normally; 0.0.0.0 when exposed

### Schema

  version            required, currently 1

  [ports]
  names              list of port names this repo needs

  [[secrets]]        repeatable; one per env file
  from               path relative to the MAIN worktree -- where real secrets live
  into               path relative to THIS worktree -- where they are written
  [secrets.set]      keys to override after copying; values are templates.
                     These are also exported into the environment of every command Grove
                     runs -- services, seeds, setup, prepare, and `grove run` -- because
                     code that reads the environment before its settings library loads
                     the file would otherwise see the pre-instance value.
                     Overrides, not secrets: .grove.toml is committed, so a real
                     credential written here is already in git. Real secrets belong in
                     the gitignored file named by `from`, which Grove copies verbatim
                     and never puts in the environment.

Grove renders configured dotenv files and overlays per-instance variables on commands it
starts; it does not provide an empty settings environment. Tests that assert application
defaults must disable dotenv loading and clear the relevant process variables in the
repo's own fixture or settings constructor.

When a repository-specific test switch tells integration tests to use Grove's managed
dependency instead of starting their own container, declare it in the corresponding
[secrets.set]. Grove renders it into the dotenv target and `grove run` exports it to the
command, without needing to know the repository's variable names.

  [[resource]]       repeatable; a datastore shared across instances
  name               identifier
  kind               "docker-shared"; grove-started containers use
                     --ulimit nofile=262144:262144 and a 100m x 3 log cap
  image              container image, used only if nothing answers on `port` already
  args               extra arguments to the container command, after the image
  port               port to probe, and to publish if grove starts it
  init               one-time command against a freshly started resource
  db_name            per-instance database name; a template

Grove reuses anything already answering on a resource's port and does not alter its
launch configuration. To adopt the fixed limit in an existing container, preserve any
needed data, then deliberately remove and recreate that container.

  [[seed]]           repeatable; data the instance needs before it is useful.
                     `grove seed --force` re-runs them all, which is how a dirtied
                     instance gets back to a known shape. Grove records each managed
                     container incarnation and re-runs seeds after resource recreation.
  name               identifier, also the marker and log file name
  cwd                working directory relative to the worktree root
  command            run once per instance, after dependencies, before services
  timeout            positive duration, default "20m"; kills the seed process group
                     on timeout, failing up with the log path and last log line
  if_exists          skip unless this path exists, relative to cwd -- for a fixture
                     that may not have been fetched

  [admission]        optional; used by `grove run --heavy -- <command>` and `grove up --heavy`
    max_load         positive finite number; omit to use available core count
    timeout          positive duration, default "10m"; covers admission only
                     Both wait for one-minute load strictly below max_load and report
                     waiting every 5s. Plain run and up do not wait. Timeout or invalid
                     load fails before starting work.
                     run --heavy polls every 2s. It reserves no capacity; use Ferry for shared slots.
                     up --heavy polls every 200ms, reserving one of two startup slots
                     under the shared state root before rechecking load. It releases
                     the slot while overloaded, and holds it through setup, seeds and
                     readiness once admitted. Queue time is separate from readiness.
                     Load averages lag and do not measure free memory.
    full_install     [1-min, 15-min] load limits, default [25, 35], for `grove gate`
                     and `grove up --gate` when setup would build a dependency tree
    link_only        [1-min, 15-min], default [60, 60], when every cached tree's
                     lockfile key is already in the store (or already in place), so
                     up only links. Both averages must be under the limits. `grove
                     gate` prints e.g. "load gate: link-only (lockfile matches store),
                     limits 60/60, load 48.0/52.0 ok" and exits 0, or 3 when holding;
                     `up --gate` waits up to `timeout`, printing the same line with
                     ": still waiting (Ns of TIMEOUT)" every 5s while it holds.

Do not write a separate `.grove.toml` to install dependencies. Use
`grove up --setup-only` (optionally `--dry-run` first): a hand-written config hashes
different cache inputs and misses the shared store. This uses the inherited project
config without starting shared containers, seeds, or services.

  [idle]             optional; tune or disable stopping of forgotten instances
  stop_after         e.g. "2h", or "off". Default "4h" when [idle] is absent. Every
                     `grove up` and `grove run` first stops this repo's sibling instances
                     with no grove command for this long, ports kept, printing one
                     `grove: stopped idle NAME (no grove command for 5h12m)` line each on
                     stderr. The instance running the command is never stopped. Idle is
                     time since the last up/run/logs/restart/seed in that worktree; service
                     logs do not count, and `status`/`ls` do not reset it.

  [[service]]        repeatable; a long-running process
  name               identifier, also the log file name
  cwd                working directory relative to the worktree root
  setup              install before first start; repeat when the command or declared inputs change
  setup_inputs       optional nonempty file list for uncached setup, relative to cwd.
                     Hashes names and contents; missing files or input changes during setup fail.
                     Requires setup; cannot accompany cache. Use cache.key for shared installs.
  prepare            run on EVERY up, before this service starts and after the services
                     declared above it are answering -- for generated code that must
                     track what it was generated from, e.g. a typed client built from
                     this worktree's own backend. It runs even when the service is
                     already up, which is the case where stale output survives unnoticed.
  command            the process to run; must accept its port, usually via a flag.
                     Omit it for a setup-only service: a repo that needs its .venv
                     but serves nothing gets setup and setup_inputs, and no ready
  ready.http         URL polled until it answers
  ready.timeout      how long to wait, e.g. "180s"
  cache.path         what setup leaves behind, relative to cwd (node_modules)
  cache.key          the files that decide it, relative to cwd (package-lock.json).
                     Worktrees whose key files match byte for byte share one copy
                     from grove's store (macOS directory clones, Linux hardlinks);
                     a changed lockfile is a new copy.
                     Only the first worktree on a lockfile pays for the install.
                     Ordinary up refreshes existing worktrees when these inputs change.
                     Concurrent readers share an entry; replacement and GC wait for them.
                     A failed refresh preserves the previous install.

Three fields run commands, and the difference between them is how often:
`setup` when its inputs change, `[[seed]]` once per instance, `prepare` every `up`. Put a
dependency install in `setup`, fixture data in `[[seed]]`, and code generation in
`prepare` -- generated output is the one that goes stale when it is only made once.
Root/workspace installs need their own setup-only [[service]] with cwd = "." and
no command. A frontend setup does not install root hook tools such as lefthook.
Use setup = "corepack pnpm install --frozen-lockfile" and
cache = {{ path = "node_modules", key = ["pnpm-lock.yaml", "pnpm-workspace.yaml"] }}
for a pnpm workspace. Omit the workspace key if that file is absent. Doctor
warns about lockfile projects with no setup at their cwd and suggests a service.

Use `cache` for dependencies safe to share. For local installs such as Python venvs,
use `setup_inputs = ["uv.lock", "pyproject.toml"]` with cwd = "backend". Without
setup_inputs or cache, only a changed setup command invalidates the marker.

### Two rules that prevent silent cross-talk

1. Bind the port explicitly and strictly. A dev server that falls back to "next free
   port" on collision will start fine and then fail to match the CORS origin the backend
   was configured with. Pass the equivalent of Vite's --strictPort.

2. Rewrite every pointer between services, not just the obvious one. A frontend often
   holds two independent addresses for its backend -- one the browser uses and one the
   dev-server proxy uses -- and each usually has a hardcoded fallback. Missing one is
   invisible until an instance answers with another instance's data.

### Exposing an instance to the local network

Exposure is opt-in in both the command and the repository config. Use
`grove up --expose` to select the default-route IPv4 address, or
`grove up --expose-host <IPv4-or-hostname>` to choose the browser-visible host explicitly
for a VPN, Tailscale, or multi-interface machine. The explicit host implies exposure.
A plain `grove up` returns the instance to localhost-only operation.

Grove supplies the values; the config decides where they belong. A remotely usable
stack normally needs all three:

1. The service command binds with `{{{{ host.bind }}}}` so exposure can switch it from
   127.0.0.1 to all interfaces.
2. Values consumed by a browser use `{{{{ host.public }}}}`, not localhost on the
   viewer's machine.
3. Server-side CORS and redirect allowlists use the same public frontend origin.

Changing exposure re-renders config and restarts the instance. The selected state is
shown by `grove status` and `grove ls`; sibling instances remain unchanged. Exposure is
not a firewall, TLS, authentication, or tunnelling feature. Development services and any
authentication bypass are reachable from other machines that can contact the host, so
use it only on a network whose reachability you understand.

### Browser failures

Grove owns application readiness; agent-browser owns its browser daemon and CDP channel.
Run `grove status` first: it probes each service's `ready.http` and separates a live
process from a served endpoint. A service reported `running` but `NOT ANSWERING` is
Grove's problem, not the browser's -- read `grove logs <service> --since-restart`, and
check `grove doctor` for a datastore that has died underneath it. Only when the service
is answering does a refused, closed, or unresponsive browser channel point at
agent-browser: start its own recovery with `agent-browser doctor --fix`, then reopen the
isolated session if needed.

## Worked example: Vite + FastAPI + MongoDB

{}

## Worktree cleanup

`grove clean` discovers worktrees in registered repositories and repeatable `--repo PATH`
repositories. Dry run is default; `--yes` / `--apply` deletes.
`--min-age` defaults to 24h (ms/s/m/h/d or seconds; 0 disables). Every candidate
must be older by HEAD reflog/commit time, .git file/index mtime and root dir mtime;
the newest activity wins. Unknown age keeps the tree; apply rechecks age. It skips primary,
locked, ferry-owned, running, open-file and dirty trees. Eligibility requires no
commits ahead of upstream, or no open PR plus a merged/closed GitHub PR and proof
HEAD reached GitHub. Detached HEAD uses branches containing HEAD. PR lookup fails
closed. Linux scans /proc once; macOS needs lsof. Apply rechecks usage and status.
It reports unique private blocks and releases registered instances after removal.
`grove prune` instead stops and forgets orphaned instances whose worktree is gone or no longer a git worktree.
`grove release [NAME...] | --stopped [--min-age 1h] [--yes]` frees the port blocks of stopped
instances and keeps their worktree, env files and database; dry run by default, refuses running
ones; the next `up` there allocates a new block. An `up` that finds the range full takes the
block of the stopped instance idle longest (over 1h) by itself and says which.

`grove free <branch>` detaches clean, idle, unlocked worktrees holding a branch (keeping folder and
branch) so git can check it out elsewhere: `grove free feature/x && git worktree add ../x feature/x`.
Prints `freed`/`kept <path>: <reason>` per worktree; exit 0 free, 1 still held, 2 usage; `--dry-run`.

## Postgres and containerised stacks

Not yet supported. Repos whose ports are baked into a compose file rather than passed on
the command line, that need a database created per instance, or that run several
repositories as one unit, need a grove newer than this one. Run `grove --version` and
check the project for a release that lists them.
"#,
        EXAMPLE
    )
}
