# grove

Give every git worktree its own dev stack (ports, env files, database) so several tickets or coding agents can run in parallel without colliding.

## Install

```sh
curl -fsSL https://github.com/carlosarraes/grove/releases/latest/download/install.sh | sh
```

Linux x86_64 and macOS arm64. For coding agents: `grove skill install`.

## Configure

Commit a `.grove.toml` at the repo root:

```toml
version = 1

[ports]
names = ["frontend", "backend"]

[[secrets]]                      # copied from the MAIN checkout: worktrees don't get gitignored files
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]                    # per-instance overrides, exported to every command grove runs
BACKEND_URL = "http://localhost:{{ port.backend }}"

[[service]]
name = "backend"
cwd = "backend"
setup = "uv sync"                # once per worktree
command = "uv run uvicorn src.main:app --reload --port {{ port.backend }}"
ready = { http = "http://localhost:{{ port.backend }}/health", timeout = "180s" }
```

`grove --llm` prints the full schema and worked examples.

## Use

From any worktree:

```sh
grove up                        # render env, start services, wait until they answer
grove status                    # ports, pids, readiness
grove run -- pytest tests/ -v   # run a command with this instance's env
grove logs backend -f           # follow a service's log
grove ls                        # every instance on the machine, with load
grove down                      # stop this instance's services
```

Sibling instances of the same repo idle for 4h are stopped by the next `grove up` or `grove run` (ports kept; tune with `[idle] stop_after`). See `grove --help` for every command.
