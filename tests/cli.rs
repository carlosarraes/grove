mod common;

use assert_cmd::Command;
use common::Fixture;
use grove::resource::NOFILE_LIMIT;
use std::net::TcpListener;
use std::path::Path;
use tempfile::TempDir;

/// A service that really binds its assigned port, so the test exercises readiness
/// polling rather than a stub that returns instantly.
const CONFIG: &str = r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]
API_URL = "http://localhost:{{ port.web }}"
INSTANCE = "{{ slug }}"

[[service]]
name = "web"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }
"#;

/// A `setup` that leaves a measurable, gitignored tree behind, the way `npm ci` does.
/// Appends rather than truncates so a rerun visibly grows it.
const SETUP_CONFIG: &str = r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]
API_URL = "http://localhost:{{ port.web }}"

[[service]]
name = "web"
setup = "mkdir -p node_modules && head -c 2097152 /dev/zero >> node_modules/blob"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }
"#;

/// A `setup` whose output is shared through the store. It logs every real run to a file
/// beside the worktrees, so a test can count installs across several of them.
const CACHE_CONFIG: &str = r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]
API_URL = "http://localhost:{{ port.web }}"

[[service]]
name = "web"
setup = "mkdir -p node_modules && head -c 1048576 /dev/zero > node_modules/blob && echo installed >> ../installs.log"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }

[service.cache]
path = "node_modules"
key = ["package-lock.json"]
"#;

const LONG_SETUP_CONFIG: &str = r#"
version = 1

[[service]]
name = "web"
setup = "sleep 60"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }
"#;

const EXPOSURE_CONFIG: &str = r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]
API_URL = "http://{{ host.public }}:{{ port.web }}"
CORS_ORIGINS = "http://{{ host.public }}:{{ port.web }}"
BIND_HOST = "{{ host.bind }}"

[[service]]
name = "web"
command = "printf '%s' '{{ host.bind }}' > bind-host.txt; exec python3 -u -m http.server {{ port.web }} --bind {{ host.bind }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }
"#;

// Production uses 20000..30000; ephemeral listeners start at 32768 on Linux and
// 49152 on macOS. Keep fixtures below both so unrelated test listeners cannot
// appear inside a health scan. Skip occupied ranges and lease each test slice.
static NEXT_SLICE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

fn claim_test_ports() -> (std::ops::Range<u16>, std::fs::File) {
    let locks = std::env::temp_dir().join("grove-cli-test-ports");
    std::fs::create_dir_all(&locks).expect("port lease directory");
    for _ in 0..90 {
        let slice = NEXT_SLICE.fetch_add(1, std::sync::atomic::Ordering::SeqCst) % 90;
        let low = 10000 + slice * 100;
        let range = low..low + 100;
        let lease = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(locks.join(low.to_string()))
            .expect("port lease");
        match lease.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(error) => panic!("port lease: {error}"),
        }
        let listeners: std::io::Result<Vec<_>> = range
            .clone()
            .map(|port| TcpListener::bind(("0.0.0.0", port)))
            .collect();
        if listeners.is_ok() {
            return (range, lease);
        }
    }
    panic!("no unoccupied CLI test range in 30000..49000");
}

struct Cli {
    state: TempDir,
    ports: std::ops::Range<u16>,
    _port_lease: std::fs::File,
    fx: Fixture,
    started: std::cell::RefCell<Vec<std::path::PathBuf>>,
    docker: Option<FakeDocker>,
}

struct FakeDocker {
    program: std::path::PathBuf,
    inspect: std::path::PathBuf,
}

impl FakeDocker {
    fn at(root: &Path, id: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let program = root.join("fake-docker");
        let inspect = root.join("docker-inspect.json");
        std::fs::write(
            &program,
            "#!/bin/sh\ncase \"$1\" in\n  inspect) cat \"$GROVE_DOCKER_INSPECT\" ;;\n  logs) cat \"$GROVE_DOCKER_LOGS\" ;;\n  *) exit 0 ;;\nesac\n",
        )
        .expect("write fake docker");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake docker");
        let fake = FakeDocker { program, inspect };
        fake.set_container(id, true, 0, Some((NOFILE_LIMIT, NOFILE_LIMIT)));
        fake
    }

    fn set_container(&self, id: &str, running: bool, exit_code: i64, nofile: Option<(u64, u64)>) {
        let ulimits = nofile.map_or_else(
            || "[]".to_string(),
            |(soft, hard)| format!(r#"[{{"Name":"nofile","Soft":{soft},"Hard":{hard}}}]"#),
        );
        std::fs::write(
            &self.inspect,
            format!(
                r#"[{{"Id":"{id}","State":{{"Running":{running},"ExitCode":{exit_code}}},"HostConfig":{{"Ulimits":{ulimits}}}}}]"#
            ),
        )
        .expect("write docker inspect fixture");
    }

    fn set_unreadable_inspect(&self) {
        std::fs::write(&self.inspect, "docker daemon response was unavailable")
            .expect("write unreadable inspect fixture");
    }

    fn set_logs(&self, root: &Path, body: &str) {
        std::fs::write(root.join("docker.log"), body).expect("write docker logs fixture");
    }
}

/// Stop whatever this test started, however the test ended. A `down` at the end of the
/// body is skipped by a panic, and the leaked server goes on holding its port — so a
/// single red test poisons every run after it.
impl Drop for Cli {
    fn drop(&mut self) {
        for worktree in self.started.borrow().iter() {
            let _ = Command::cargo_bin("grove")
                .expect("binary")
                .current_dir(worktree)
                .env("GROVE_STATE_DIR", self.state.path())
                .arg("down")
                .output();
        }
    }
}

impl Cli {
    fn new() -> Self {
        Cli::with_config(CONFIG)
    }

    fn with_config(config: &str) -> Self {
        let fx = Fixture::new();
        std::fs::create_dir_all(fx.main.join("backend")).expect("mkdir");
        std::fs::write(
            fx.main.join("backend/.env.local"),
            "AUTH__API_KEY=sk_live\nAPI_URL=http://localhost:8000\n",
        )
        .expect("main env");
        std::fs::write(fx.main.join(".grove.toml"), config).expect("config");
        // Gitignored, exactly as in a real repo — which is the whole reason a worktree
        // arrives without it. Committing it here would make every test a no-op.
        std::fs::write(fx.main.join(".gitignore"), ".env.local\nnode_modules/\n")
            .expect("gitignore");
        common::git(&fx.main, &["add", "."]);
        // A developer may globally ignore `.grove.toml` while keeping repo configs
        // explicitly tracked. This fixture requires the latter regardless of ambient
        // Git configuration.
        common::git(&fx.main, &["add", "--force", ".grove.toml"]);
        common::git(&fx.main, &["commit", "-m", "add grove config"]);

        let (ports, port_lease) = claim_test_ports();
        let state = TempDir::new().expect("tempdir");
        // Existing resource fixtures isolate Docker and TCP. Supply their host client
        // at the same external boundary; readiness-specific tests use a real Python script.
        use std::os::unix::fs::PermissionsExt;
        // No test asks the real t3 or gh: `prune` reads these unless a test points
        // GROVE_T3_THREADS or GROVE_GH_PRS at fixtures of its own.
        std::fs::write(state.path().join("no-threads.json"), "[]").expect("threads fixture");
        std::fs::write(state.path().join("no-prs.json"), "[]").expect("prs fixture");
        let client = state.path().join("mongosh");
        std::fs::write(&client, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
        Cli {
            state,
            ports,
            _port_lease: port_lease,
            fx,
            started: std::cell::RefCell::new(Vec::new()),
            docker: None,
        }
    }

    fn with_fake_docker(config: &str, id: &str) -> Self {
        let mut cli = Cli::with_config(config);
        cli.docker = Some(FakeDocker::at(cli.state.path(), id));
        cli
    }

    /// A worktree whose services this harness is responsible for stopping.
    fn worktree(&self, slug: &str) -> std::path::PathBuf {
        let path = self.fx.add_worktree(slug);
        self.started.borrow_mut().push(path.clone());
        path
    }

    fn port_range(&self) -> String {
        format!("{}-{}", self.ports.start, self.ports.end)
    }

    fn client_path(&self) -> std::ffi::OsString {
        let mut paths = vec![self.state.path().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        std::env::join_paths(paths).unwrap()
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
        self.run_env(cwd, &[], args)
    }

    fn run_env(
        &self,
        cwd: &Path,
        envs: &[(&str, &str)],
        args: &[&str],
    ) -> assert_cmd::assert::Assert {
        let mut command = Command::cargo_bin("grove").expect("binary");
        // `health` reads the host's memory; a loaded or swapped-out host must not decide
        // whether these tests pass. Callers may override either.
        command
            .env("GROVE_MEMORY_FREE_PCT", "50")
            .env("GROVE_SWAP_USED_PCT", "0");
        command
            .current_dir(cwd)
            .env("GROVE_STATE_DIR", self.state.path())
            .env("GROVE_CACHE_DIR", self.state.path().join("store"))
            .env("PATH", self.client_path())
            .env("GROVE_PORT_RANGE", self.port_range())
            .env(
                "GROVE_T3_THREADS",
                self.state.path().join("no-threads.json"),
            )
            .env("GROVE_GH_PRS", self.state.path().join("no-prs.json"))
            .env_remove("GROVE_MACOS_CLONE");
        if let Some(docker) = &self.docker {
            command
                .env("GROVE_DOCKER", &docker.program)
                .env("PATH", self.client_path())
                .env("GROVE_DOCKER_INSPECT", &docker.inspect)
                .env("GROVE_DOCKER_LOGS", self.state.path().join("docker.log"));
        }
        command.envs(envs.iter().copied());
        command.args(args).assert()
    }
}

fn service_pid(cli: &Cli, worktree: &Path, service: &str) -> u64 {
    let output = cli
        .run(worktree, &["status", "--json"])
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&output).expect("status JSON");
    status["services"][service]["pid"]
        .as_u64()
        .expect("running service pid")
}

#[test]
fn exposure_changes_restart_and_rerender_once_and_plain_up_returns_to_local() {
    let cli = Cli::with_config(EXPOSURE_CONFIG);
    let wt = cli.worktree("feat_search");

    cli.run(&wt, &["up"]).success();
    let local_pid = service_pid(&cli, &wt, "web");
    let local_env = std::fs::read_to_string(wt.join("backend/.env.local")).expect("local env");
    assert!(
        local_env.contains("API_URL=http://localhost:"),
        "{local_env}"
    );
    assert!(local_env.contains("BIND_HOST=127.0.0.1"), "{local_env}");
    assert_eq!(
        std::fs::read_to_string(wt.join("bind-host.txt")).expect("bind host"),
        "127.0.0.1"
    );

    let exposed = cli
        .run(&wt, &["up", "--expose-host", "dev-mac.local"])
        .success();
    let exposed_stdout = String::from_utf8_lossy(&exposed.get_output().stdout);
    let exposed_stderr = String::from_utf8_lossy(&exposed.get_output().stderr);
    assert!(
        exposed_stdout.contains("http://dev-mac.local:"),
        "{exposed_stdout}"
    );
    assert!(exposed_stderr.contains("warning"), "{exposed_stderr}");
    assert!(exposed_stderr.contains("dev-mac.local"), "{exposed_stderr}");

    let exposed_pid = service_pid(&cli, &wt, "web");
    assert_ne!(
        exposed_pid, local_pid,
        "changing exposure must restart services"
    );
    let exposed_env = std::fs::read_to_string(wt.join("backend/.env.local")).expect("exposed env");
    assert!(
        exposed_env.contains("API_URL=http://dev-mac.local:"),
        "{exposed_env}"
    );
    assert!(exposed_env.contains("BIND_HOST=0.0.0.0"), "{exposed_env}");
    assert_eq!(
        std::fs::read_to_string(wt.join("bind-host.txt")).expect("bind host"),
        "0.0.0.0"
    );

    cli.run(&wt, &["up", "--expose-host", "dev-mac.local"])
        .success();
    assert_eq!(
        service_pid(&cli, &wt, "web"),
        exposed_pid,
        "repeating the same exposure must remain idempotent"
    );

    cli.run(&wt, &["up", "--expose-host", "dev-mac-2.local"])
        .success();
    let changed_host_pid = service_pid(&cli, &wt, "web");
    assert_ne!(
        changed_host_pid, exposed_pid,
        "changing only the public host must restart services"
    );
    let changed_host_env =
        std::fs::read_to_string(wt.join("backend/.env.local")).expect("changed host env");
    assert!(
        changed_host_env.contains("API_URL=http://dev-mac-2.local:"),
        "{changed_host_env}"
    );

    cli.run(&wt, &["up"]).success();
    assert_ne!(
        service_pid(&cli, &wt, "web"),
        changed_host_pid,
        "plain up is the transition back to loopback"
    );
    let local_again =
        std::fs::read_to_string(wt.join("backend/.env.local")).expect("local env again");
    assert!(
        local_again.contains("API_URL=http://localhost:"),
        "{local_again}"
    );
    assert!(local_again.contains("BIND_HOST=127.0.0.1"), "{local_again}");

    cli.run(&wt, &["down"]).success();
}

#[test]
fn invalid_exposure_host_changes_neither_files_state_nor_processes() {
    let cli = Cli::with_config(EXPOSURE_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let pid = service_pid(&cli, &wt, "web");
    let env = std::fs::read_to_string(wt.join("backend/.env.local")).expect("env");

    let failed = cli
        .run(&wt, &["up", "--expose-host", "http://dev-mac.local"])
        .failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr);
    assert!(stderr.contains("http://dev-mac.local"), "{stderr}");

    assert_eq!(service_pid(&cli, &wt, "web"), pid);
    assert_eq!(
        std::fs::read_to_string(wt.join("backend/.env.local")).expect("env after failure"),
        env
    );
    let status = cli.run(&wt, &["status", "--json"]).success();
    let parsed: serde_json::Value =
        serde_json::from_slice(&status.get_output().stdout).expect("status JSON");
    assert_eq!(parsed["exposed"], false, "{parsed}");

    cli.run(&wt, &["down"]).success();
}

#[test]
fn a_failed_exposed_start_retains_the_rendered_target_without_old_processes() {
    let config = EXPOSURE_CONFIG.replace(
        "command = \"printf",
        "prepare = \"test '{{ host.bind }}' != '0.0.0.0'\"\ncommand = \"printf",
    );
    let cli = Cli::with_config(&config);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    cli.run(&wt, &["up", "--expose-host", "dev-mac.local"])
        .failure();

    let env = std::fs::read_to_string(wt.join("backend/.env.local")).expect("target env");
    assert!(env.contains("API_URL=http://dev-mac.local:"), "{env}");
    assert!(env.contains("BIND_HOST=0.0.0.0"), "{env}");
    let status = cli.run(&wt, &["status", "--json"]).success();
    let parsed: serde_json::Value =
        serde_json::from_slice(&status.get_output().stdout).expect("status JSON");
    assert_eq!(parsed["exposed"], true, "{parsed}");
    assert_eq!(parsed["public_host"], "dev-mac.local", "{parsed}");
    assert_eq!(
        parsed["services"]["web"]["running"], false,
        "the old local process must be stopped before exposed prepare runs: {parsed}"
    );
}

#[test]
fn restart_and_run_reuse_the_persisted_exposure() {
    let cli = Cli::with_config(EXPOSURE_CONFIG);
    let wt = cli.worktree("remote_demo");
    cli.run(&wt, &["up", "--expose-host", "dev-mac.local"])
        .success();
    let before = service_pid(&cli, &wt, "web");

    cli.run(
        &wt,
        &[
            "run",
            "--",
            "sh",
            "-c",
            "printf '%s|%s' \"$API_URL\" \"$BIND_HOST\" > run-exposure.txt",
        ],
    )
    .success();
    let run_env = std::fs::read_to_string(wt.join("run-exposure.txt")).expect("run env");
    assert!(run_env.contains("http://dev-mac.local:"), "{run_env}");
    assert!(run_env.ends_with("|0.0.0.0"), "{run_env}");

    let restarted = cli.run(&wt, &["restart", "web"]).success();
    let stdout = String::from_utf8_lossy(&restarted.get_output().stdout);
    assert!(stdout.contains("http://dev-mac.local:"), "{stdout}");
    assert_ne!(service_pid(&cli, &wt, "web"), before);
    assert_eq!(
        std::fs::read_to_string(wt.join("bind-host.txt")).expect("bind host"),
        "0.0.0.0"
    );

    cli.run(&wt, &["down"]).success();
}

#[test]
fn status_reports_the_persisted_exposure_in_text_and_json() {
    let cli = Cli::with_config(EXPOSURE_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up", "--expose-host", "dev-mac.local"])
        .success();

    let text = cli.run(&wt, &["status"]).success();
    let stdout = String::from_utf8_lossy(&text.get_output().stdout);
    assert!(stdout.contains("http://dev-mac.local:"), "{stdout}");
    assert!(stdout.contains("exposure"), "{stdout}");
    assert!(stdout.contains("dev-mac.local"), "{stdout}");

    let json = cli.run(&wt, &["status", "--json"]).success();
    let parsed: serde_json::Value =
        serde_json::from_slice(&json.get_output().stdout).expect("status JSON");
    assert_eq!(parsed["exposed"], true, "{parsed}");
    assert_eq!(parsed["public_host"], "dev-mac.local", "{parsed}");

    cli.run(&wt, &["down"]).success();
    let stopped = cli.run(&wt, &["status", "--json"]).success();
    let parsed: serde_json::Value =
        serde_json::from_slice(&stopped.get_output().stdout).expect("stopped status JSON");
    assert_eq!(
        parsed["exposed"], true,
        "down must preserve the mode: {parsed}"
    );
    assert_eq!(parsed["public_host"], "dev-mac.local", "{parsed}");
}

#[test]
fn ls_distinguishes_an_exposed_instance_without_touching_its_local_sibling() {
    let cli = Cli::with_config(EXPOSURE_CONFIG);
    let local = cli.worktree("local_ticket");
    let exposed = cli.worktree("remote_demo");
    cli.run(&local, &["up"]).success();
    let local_pid = service_pid(&cli, &local, "web");
    cli.run(&exposed, &["up", "--expose-host", "dev-mac.local"])
        .success();

    assert_eq!(
        service_pid(&cli, &local, "web"),
        local_pid,
        "exposing one instance must not restart its sibling"
    );

    let text = cli.run(&local, &["ls"]).success();
    let stdout = String::from_utf8_lossy(&text.get_output().stdout);
    let exposed_row = stdout
        .lines()
        .find(|line| line.contains("remote_demo"))
        .expect("exposed row");
    let local_row = stdout
        .lines()
        .find(|line| line.contains("local_ticket"))
        .expect("local row");
    assert!(
        exposed_row.contains("exposed dev-mac.local"),
        "{exposed_row}"
    );
    assert!(!local_row.contains("exposed"), "{local_row}");

    let json = cli.run(&local, &["ls", "--json"]).success();
    let parsed: serde_json::Value =
        serde_json::from_slice(&json.get_output().stdout).expect("ls JSON");
    let instances = parsed["instances"].as_array().expect("instances");
    let by_slug = |slug: &str| {
        instances
            .iter()
            .find(|instance| instance["slug"] == slug)
            .unwrap_or_else(|| panic!("missing {slug}: {parsed}"))
    };
    assert_eq!(by_slug("remote_demo")["exposed"], true);
    assert_eq!(by_slug("remote_demo")["public_host"], "dev-mac.local");
    assert_eq!(by_slug("local_ticket")["exposed"], false);
    assert_eq!(by_slug("local_ticket")["public_host"], "localhost");

    cli.run(&local, &["down"]).success();
    cli.run(&exposed, &["down"]).success();
}

#[test]
fn doctor_warns_that_an_exposed_instance_crosses_the_loopback_boundary() {
    let cli = Cli::with_config(EXPOSURE_CONFIG);
    let wt = cli.worktree("remote_demo");
    cli.run(&wt, &["up", "--expose-host", "dev-mac.local"])
        .success();

    let output = cli.run(&wt, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    assert!(stdout.contains("warn"), "{stdout}");
    assert!(stdout.contains("dev-mac.local"), "{stdout}");
    assert!(stdout.contains("authentication bypass"), "{stdout}");
    assert!(stdout.contains("other machines"), "{stdout}");

    cli.run(&wt, &["down"]).success();
}

#[test]
fn help_names_the_shared_container_open_file_limit() {
    let out = Command::cargo_bin("grove")
        .expect("binary")
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out);

    assert!(
        stdout.contains(&format!("nofile={NOFILE_LIMIT}")),
        "{stdout}"
    );
    assert!(stdout.contains("environment overlaid"), "{stdout}");
    assert!(stdout.contains("resource recreation"), "{stdout}");
}

#[test]
fn up_help_names_network_exposure_and_its_host_override() {
    let out = Command::cargo_bin("grove")
        .expect("binary")
        .args(["up", "--help"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out);

    assert!(stdout.contains("--expose"), "{stdout}");
    assert!(stdout.contains("--expose-host <HOST>"), "{stdout}");
    assert!(stdout.contains("--footprint"), "{stdout}");
    assert!(stdout.contains("--setup-only"), "{stdout}");
    assert!(stdout.contains("--dry-run"), "{stdout}");
    assert!(
        stdout.contains("walks the worktree; off by default"),
        "{stdout}"
    );
    assert!(stdout.contains("local network"), "{stdout}");
    assert!(stdout.contains("default-route"), "{stdout}");
}

#[test]
fn setup_only_stores_and_links_dependencies_without_starting_services() {
    let config = format!(
        "{CACHE_CONFIG}\n[[resource]]\nname = \"mongo\"\nkind = \"docker-shared\"\nimage = \"mongo:8\"\nport = 27017\n\n[[seed]]\nname = \"sample\"\ncommand = \"touch seed-ran\"\n"
    );
    let cli = Cli::with_fake_docker(&config, "setup-only-mongo");
    cli.docker.as_ref().unwrap().set_container(
        "setup-only-mongo",
        false,
        0,
        Some((NOFILE_LIMIT, NOFILE_LIMIT)),
    );
    with_lockfile(&cli, "setup-only-lock\n");
    let first = cli.worktree("setup_first");
    let output = cli
        .run(&first, &["up", "--setup-only"])
        .success()
        .get_output()
        .clone();
    let terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        terminal.contains("web: cache miss, installed and stored"),
        "{terminal}"
    );
    assert!(
        terminal.contains("setup-only: 1 services set up, 0 started"),
        "{terminal}"
    );
    assert!(!terminal.contains("started shared"), "{terminal}");
    assert!(!first.join("seed-ran").exists());
    assert!(!terminal.contains("mkdir -p node_modules"), "{terminal}");
    assert_eq!(installs(&cli), 1);
    let status = cli
        .run(&first, &["status"])
        .success()
        .get_output()
        .stdout
        .clone();
    let status = String::from_utf8_lossy(&status);
    assert!(
        status.contains("web") && status.contains("stopped"),
        "{status}"
    );
    let stored_hash = registry_of(&cli).get(&first).unwrap().unwrap().cache_keys["web"].clone();
    assert!(terminal.contains(&stored_hash[..8]), "{terminal}");
    assert!(!terminal.contains(&stored_hash), "{terminal}");

    let second = cli.worktree("setup_second");
    let output = cli
        .run(&second, &["up", "--setup-only"])
        .success()
        .get_output()
        .clone();
    let terminal = String::from_utf8_lossy(&output.stderr);
    assert!(
        terminal.contains("web: cache hit, linked node_modules from store"),
        "{terminal}"
    );
    assert!(
        terminal.contains("setup-only: 1 services set up, 0 started"),
        "{terminal}"
    );
    assert_eq!(installs(&cli), 1);
}

#[test]
fn setup_only_rejects_fresh_and_exposure_options() {
    let cli = Cli::new();
    let wt = cli.worktree("setup_conflicts");
    cli.run(&wt, &["up", "--setup-only", "--fresh"])
        .failure()
        .code(2);
    cli.run(&wt, &["up", "--setup-only", "--expose"])
        .failure()
        .code(2);
    cli.run(&wt, &["up", "--setup-only", "--expose-host", "dev.local"])
        .failure()
        .code(2);
    cli.run(&wt, &["up", "--dry-run"]).failure().code(2);
}

#[test]
fn setup_only_and_plain_up_share_store_entries_in_both_directions() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "shared-cache-input\n");
    let setup_first = cli.worktree("setup_first");
    cli.run(&setup_first, &["up", "--setup-only"]).success();
    let plain_second = cli.worktree("plain_second");
    let plain = cli
        .run(&plain_second, &["up"])
        .success()
        .get_output()
        .stderr
        .clone();
    assert!(
        String::from_utf8_lossy(&plain).contains("linking dependencies from the store"),
        "{}",
        String::from_utf8_lossy(&plain)
    );
    cli.run(&plain_second, &["down"]).success();
    assert_eq!(installs(&cli), 1);

    let plain_first = cli.worktree("plain_first");
    std::fs::write(
        plain_first.join("package-lock.json"),
        "second-cache-input\n",
    )
    .unwrap();
    cli.run(&plain_first, &["up"]).success();
    cli.run(&plain_first, &["down"]).success();
    let setup_second = cli.worktree("setup_second");
    std::fs::write(
        setup_second.join("package-lock.json"),
        "second-cache-input\n",
    )
    .unwrap();
    let setup = cli
        .run(&setup_second, &["up", "--setup-only"])
        .success()
        .get_output()
        .stderr
        .clone();
    assert!(
        String::from_utf8_lossy(&setup).contains("web: cache hit, linked node_modules from store"),
        "{}",
        String::from_utf8_lossy(&setup)
    );
    assert_eq!(installs(&cli), 2);
}

#[test]
fn setup_only_dry_run_reports_cache_decisions_without_changing_the_worktree() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "dry-run-cache-input\n");
    let miss = cli.worktree("dry_miss");
    let output = cli
        .run(&miss, &["up", "--setup-only", "--dry-run"])
        .success()
        .get_output()
        .clone();
    let terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        terminal.contains("web: cache miss (full install)"),
        "{terminal}"
    );
    assert!(terminal.contains("setup-only dry-run"), "{terminal}");
    assert!(!terminal.contains("package-lock.json"), "{terminal}");
    assert!(!terminal.contains("mkdir -p node_modules"), "{terminal}");
    assert!(!miss.join("node_modules").exists());
    assert_eq!(installs(&cli), 0);

    let primed = cli.worktree("dry_primed");
    cli.run(&primed, &["up", "--setup-only"]).success();
    let hit = cli.worktree("dry_hit");
    let output = cli
        .run(&hit, &["up", "--setup-only", "--dry-run"])
        .success()
        .get_output()
        .clone();
    let terminal = String::from_utf8_lossy(&output.stderr);
    assert!(
        terminal.contains("web: cache hit (link-only)"),
        "{terminal}"
    );
    assert!(!hit.join("node_modules").exists());
    assert_eq!(installs(&cli), 1);
}

#[test]
fn setup_only_restarts_a_service_stopped_for_dependency_replacement() {
    let cli = writer_fixture();
    let wt = cli.worktree("setup_writer");
    cli.run(&wt, &["up"]).success();
    let old = service_pid(&cli, &wt, "web");
    std::fs::write(wt.join("package-lock.json"), "changed lock\n").unwrap();
    let output = cli
        .run(&wt, &["up", "--setup-only"])
        .success()
        .get_output()
        .clone();
    assert_ne!(service_pid(&cli, &wt, "web"), old);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("setup-only: 1 services set up, 0 started")
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("stops")).unwrap(),
        "old:True\n"
    );
}

/// The headline: a worktree with no env file, no ports, and no setup becomes a running
/// instance in one command.
#[test]
fn up_starts_an_instance_in_a_worktree_that_had_nothing() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    assert!(!wt.join("backend/.env.local").exists(), "precondition");

    let out = cli.run(&wt, &["up"]).success().get_output().stdout.clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    let env = std::fs::read_to_string(wt.join("backend/.env.local")).expect("env written");
    assert!(env.contains("AUTH__API_KEY=sk_live"), "{env}");
    assert!(env.contains("INSTANCE=feat_search"), "{env}");

    let port: u16 = env
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL rewritten to this instance's port")
        .parse()
        .expect("port");
    assert!(
        stdout.contains(&port.to_string()),
        "up must print the port an agent needs: {stdout}"
    );
    assert!(
        ureq::get(format!("http://127.0.0.1:{port}/"))
            .call()
            .is_ok(),
        "the service must actually be listening on {port}"
    );

    cli.run(&wt, &["down"]).success();
}

#[test]
fn two_worktrees_run_at_once_without_touching_each_other() {
    let cli = Cli::new();
    let a = cli.worktree("fix_login");
    let b = cli.worktree("feat_search");

    cli.run(&a, &["up"]).success();
    cli.run(&b, &["up"]).success();

    let port_of = |wt: &Path| -> u16 {
        std::fs::read_to_string(wt.join("backend/.env.local"))
            .expect("env")
            .lines()
            .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
            .expect("API_URL")
            .parse()
            .expect("port")
    };
    let (pa, pb) = (port_of(&a), port_of(&b));
    assert_ne!(pa, pb);
    assert!(ureq::get(format!("http://127.0.0.1:{pa}/")).call().is_ok());
    assert!(ureq::get(format!("http://127.0.0.1:{pb}/")).call().is_ok());

    // Stopping one must leave the other serving.
    cli.run(&a, &["down"]).success();
    assert!(
        ureq::get(format!("http://127.0.0.1:{pb}/")).call().is_ok(),
        "the second instance died with the first"
    );

    cli.run(&b, &["down"]).success();
}

/// `down` runs in a different process than `up`, so the pids have to survive in the
/// registry rather than in memory.
#[test]
fn down_stops_a_service_started_by_an_earlier_invocation() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let port: u16 = std::fs::read_to_string(wt.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");

    cli.run(&wt, &["down"]).success();

    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        ureq::get(format!("http://127.0.0.1:{port}/"))
            .call()
            .is_err(),
        "the service is still listening on {port} after down"
    );
}

#[test]
fn status_reports_the_ports_as_json_for_agents() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(&wt, &["status", "--json"])
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value =
        serde_json::from_slice(&out).expect("status --json must emit valid json");

    assert_eq!(parsed["slug"], "feat_search");
    assert!(parsed["ports"]["web"].as_u64().is_some(), "{parsed}");
    assert_eq!(parsed["services"]["web"]["running"], true, "{parsed}");

    cli.run(&wt, &["down"]).success();
}

/// An agent outside a worktree asks about it by the name `grove ls` prints, or by path,
/// and gets that instance, not the one it happens to stand in.
#[test]
fn status_doctor_and_down_target_an_instance_by_name_or_path() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let elsewhere = cli.state.path().to_path_buf(); // not a git repo
    let status = |target: &str| -> serde_json::Value {
        let out = cli
            .run(&elsewhere, &["status", target, "--json"])
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };

    for target in ["feat_search", wt.to_str().unwrap()] {
        let parsed = status(target);
        assert_eq!(parsed["slug"], "feat_search", "{target}: {parsed}");
        assert_eq!(parsed["services"]["web"]["running"], true, "{parsed}");
    }
    // The hints act on the current worktree, so from elsewhere they start with a cd.
    let text = |cwd: &std::path::Path| {
        let out = cli.run(cwd, &["status", "feat_search"]).success();
        String::from_utf8_lossy(&out.get_output().stdout).into_owned()
    };
    let outside = text(&elsewhere);
    assert!(outside.contains("instance  feat_search"), "{outside}");
    assert!(
        outside.contains(&format!("  cd {}", wt.display())),
        "{outside}"
    );
    let inside = text(&wt);
    assert!(!inside.contains("  cd "), "{inside}");

    let doctor = cli.run(&elsewhere, &["doctor", "feat_search"]);
    let out = String::from_utf8_lossy(&doctor.get_output().stdout).into_owned();
    assert!(out.contains("worktree feat_search"), "{out}");

    cli.run(&elsewhere, &["down", "feat_search"])
        .success()
        .stdout(predicates::str::contains("stopped feat_search"));
    assert_eq!(status("feat_search")["services"]["web"]["running"], false);
}

#[test]
fn status_worktree_flag_aliases_the_positional_target() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let elsewhere = cli.state.path().to_path_buf();

    let positional = cli
        .run(&elsewhere, &["status", "feat_search", "--json"])
        .success();
    let flagged = cli
        .run(
            &elsewhere,
            &["status", "--worktree", "feat_search", "--json"],
        )
        .success();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&flagged.get_output().stdout).unwrap(),
        serde_json::from_slice::<serde_json::Value>(&positional.get_output().stdout).unwrap()
    );

    let current = cli
        .run(&wt, &["status", "--worktree", ".", "--json"])
        .success();
    let current: serde_json::Value = serde_json::from_slice(&current.get_output().stdout).unwrap();
    assert_eq!(current["slug"], "feat_search");

    let conflict = cli
        .run(&elsewhere, &["status", "feat_search", "--worktree", "."])
        .failure();
    assert_eq!(conflict.get_output().status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&conflict.get_output().stderr).contains("--worktree"),
        "{}",
        String::from_utf8_lossy(&conflict.get_output().stderr)
    );
}

#[test]
fn an_unknown_instance_name_points_at_grove_ls() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    for command in ["status", "doctor", "down"] {
        let out = cli
            .run(&wt, &[command, "mon_nope"])
            .failure()
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8_lossy(&out);
        assert!(
            err.contains("no instance named `mon_nope`")
                && err.contains("`grove ls` lists instances"),
            "{command}: {err}"
        );
    }
    // A sweep and a named target contradict each other.
    cli.run(&wt, &["down", "feat_search", "--idle", "2h"])
        .failure();
}

#[test]
fn logs_show_what_the_service_printed() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(&wt, &["logs", "web"])
        .success()
        .get_output()
        .stdout
        .clone();

    assert!(
        String::from_utf8_lossy(&out).contains("Serving HTTP"),
        "logs must surface the service's own output"
    );

    cli.run(&wt, &["down"]).success();
}

/// The guard. Rendering here would overwrite the real `.env.local` that every instance
/// reads from.
#[test]
fn up_refuses_to_run_in_the_main_worktree() {
    let cli = Cli::new();
    let before = std::fs::read_to_string(cli.fx.main.join("backend/.env.local")).expect("read");

    let assert = cli.run(&cli.fx.main, &["up"]).failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();

    assert!(
        stderr.contains("main worktree") || stderr.contains("main checkout"),
        "must say why it refused: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(cli.fx.main.join("backend/.env.local")).expect("read"),
        before,
        "the main checkout's env was modified"
    );
}

#[test]
fn an_unconfigured_repo_points_the_agent_at_the_schema() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    // Unconfigured means nowhere: a main checkout that still has one is the case the
    // fallback covers, not this one.
    std::fs::remove_file(wt.join(".grove.toml")).expect("remove config");
    std::fs::remove_file(cli.fx.main.join(".grove.toml")).expect("remove config");

    let assert = cli.run(&wt, &["up"]).failure();

    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
    assert!(stderr.contains("grove --llm"), "{stderr}");
    assert!(
        stderr.contains(&format!("no .grove.toml in {}", wt.display())),
        "must name the worktree the agent is standing in: {stderr}"
    );
}

#[test]
fn doctor_passes_in_a_worktree_that_is_ready_to_start() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");

    let out = cli
        .run(&wt, &["doctor"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    assert!(stdout.contains("backend/.env.local"), "{stdout}");
    assert!(stdout.contains("feat_search"), "{stdout}");
}

/// The failure grove exists to prevent, reported before anything is started.
#[test]
fn doctor_names_the_env_file_missing_from_the_main_checkout() {
    let cli = Cli::new();
    std::fs::remove_file(cli.fx.main.join("backend/.env.local")).expect("remove");
    let wt = cli.worktree("feat_search");

    let assert = cli.run(&wt, &["doctor"]).failure();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();

    assert!(stdout.contains("backend/.env.local"), "{stdout}");
    assert!(
        stdout.contains(&cli.fx.main.display().to_string()),
        "must point at the main checkout, where the fix belongs: {stdout}"
    );
}

#[test]
fn doctor_in_an_unconfigured_repo_points_at_the_schema() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    std::fs::remove_file(wt.join(".grove.toml")).expect("remove config");
    std::fs::remove_file(cli.fx.main.join(".grove.toml")).expect("remove config");

    let assert = cli.run(&wt, &["doctor"]).failure();

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&assert.get_output().stdout),
        String::from_utf8_lossy(&assert.get_output().stderr)
    );
    assert!(combined.contains("grove --llm"), "{combined}");
}

#[test]
fn doctor_warns_that_the_main_worktree_cannot_be_started() {
    let cli = Cli::new();

    let assert = cli.run(&cli.fx.main, &["doctor"]).failure();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();

    assert!(
        stdout.contains("main worktree"),
        "must explain why this directory cannot host an instance: {stdout}"
    );
}

#[test]
fn doctor_reports_a_healthy_managed_resource_identity_and_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(
        &resource_seed_config(port, "true"),
        "healthy-container-abcdef",
    );
    let wt = cli.worktree("feat_search");

    let output = cli.run(&wt, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    assert!(stdout.contains("healthy-cont"), "{stdout}");
    assert!(
        stdout.contains(&format!("nofile={NOFILE_LIMIT}:{NOFILE_LIMIT}")),
        "{stdout}"
    );
}

/// An existing container keeps its launch options, so doctor only names an uncapped log;
/// recreating the datastore stays the user's decision, and doctor still passes.
#[test]
fn doctor_names_an_uncapped_container_log_without_failing() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(&resource_seed_config(port, "true"), "uncapped-log");
    let inspect = &cli.docker.as_ref().expect("fake docker").inspect;
    let with_log = |config: serde_json::Value| {
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(inspect).unwrap()).unwrap();
        json[0]["HostConfig"]["LogConfig"] =
            serde_json::json!({"Type": "json-file", "Config": config});
        std::fs::write(inspect, json.to_string()).unwrap();
    };
    let wt = cli.worktree("feat_search");

    with_log(serde_json::json!({}));
    let output = cli.run(&wt, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(
        stdout.contains("mongo: container log is uncapped (json-file, no max-size)"),
        "{stdout}"
    );
    assert!(stdout.contains("`docker rm` + `grove up`"), "{stdout}");
    assert!(stdout.contains("needs your decision"), "{stdout}");

    with_log(serde_json::json!({"max-size": "100m", "max-file": "3"}));
    let output = cli.run(&wt, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(!stdout.contains("log is uncapped"), "{stdout}");
}

#[test]
fn doctor_warns_when_a_managed_resource_has_an_old_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(&resource_seed_config(port, "true"), "old-limit-container");
    cli.docker.as_ref().expect("fake docker").set_container(
        "old-limit-container",
        true,
        0,
        Some((1024, 1024)),
    );
    let wt = cli.worktree("feat_search");

    let output = cli.run(&wt, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    assert!(stdout.contains("warn"), "{stdout}");
    assert!(
        stdout.contains(&format!("expected {NOFILE_LIMIT}:{NOFILE_LIMIT}")),
        "{stdout}"
    );
    assert!(stdout.contains("observed 1024:1024"), "{stdout}");
}

#[test]
fn doctor_explains_a_stopped_managed_resource() {
    // Binding port zero allocates a nonzero port, so no listener can own this
    // destination. An ephemeral port released here can be reused by another test.
    let port = 0;
    let cli = Cli::with_fake_docker(
        &resource_seed_config(port, "true"),
        "stopped-container-abcdef",
    );
    let docker = cli.docker.as_ref().expect("fake docker");
    docker.set_container("stopped-container-abcdef", false, 133, None);
    docker.set_logs(cli.state.path(), "MongoDB abort: Too many open files\n");
    let wt = cli.worktree("feat_search");

    let output = cli.run(&wt, &["doctor"]).failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    assert!(stdout.contains("exit 133"), "{stdout}");
    assert!(stdout.contains("Too many open files"), "{stdout}");
    assert!(stdout.contains("preserve"), "{stdout}");
    assert!(stdout.contains("recreate"), "{stdout}");
}

#[test]
fn doctor_keeps_an_answering_external_resource_valid_when_docker_is_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(&resource_seed_config(port, "true"), "unused");
    cli.docker
        .as_ref()
        .expect("fake docker")
        .set_unreadable_inspect();
    let wt = cli.worktree("feat_search");

    let output = cli.run(&wt, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    assert!(stdout.contains("external or unobserved"), "{stdout}");
}

#[test]
fn doctor_fails_when_an_absent_resource_needs_unavailable_docker() {
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("find port")
        .local_addr()
        .expect("address")
        .port();
    let cli = Cli::with_fake_docker(&resource_seed_config(port, "true"), "unused");
    cli.docker
        .as_ref()
        .expect("fake docker")
        .set_unreadable_inspect();
    let wt = cli.worktree("feat_search");

    let output = cli.run(&wt, &["doctor"]).failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    assert!(
        stdout.contains("Docker cannot inspect or start"),
        "{stdout}"
    );
}

/// A fresh machine has no grove container yet. Docker 29+ reports that in lowercase,
/// and grove must still read it as "missing, will create" rather than "Docker broken".
#[test]
fn doctor_treats_a_missing_managed_container_as_startable_across_docker_versions() {
    use std::os::unix::fs::PermissionsExt;
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("find port")
        .local_addr()
        .expect("address")
        .port();
    for message in [
        "Error: No such object: grove-mongo",
        "error: no such object: grove-mongo",
    ] {
        let cli = Cli::with_fake_docker(&resource_seed_config(port, "true"), "unused");
        let docker = cli.docker.as_ref().expect("fake docker");
        std::fs::write(
            &docker.program,
            format!("#!/bin/sh\ncase \"$1\" in\n  inspect) echo '{message}' >&2; echo '[]'; exit 1 ;;\n  *) exit 0 ;;\nesac\n"),
        )
        .expect("write fake docker");
        std::fs::set_permissions(&docker.program, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake docker");
        let wt = cli.worktree("feat_search");

        let output = cli.run(&wt, &["doctor"]).success();
        let stdout = String::from_utf8_lossy(&output.get_output().stdout);

        assert!(
            stdout.contains("`grove up` will start"),
            "{message}: {stdout}"
        );
        assert!(!stdout.contains("cannot inspect"), "{message}: {stdout}");
    }
}

#[test]
fn ls_lists_every_running_instance() {
    let cli = Cli::new();
    let a = cli.worktree("fix_login");
    let b = cli.worktree("feat_search");
    cli.run(&a, &["up"]).success();
    cli.run(&b, &["up"]).success();

    let out = cli.run(&a, &["ls"]).success().get_output().stdout.clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    assert!(stdout.contains("fix_login"), "{stdout}");
    assert!(stdout.contains("feat_search"), "{stdout}");

    cli.run(&a, &["down"]).success();
    cli.run(&b, &["down"]).success();
}

#[test]
fn list_shows_known_and_unknown_owners_in_text_and_json() {
    let cli = Cli::with_config("version = 1\n");
    let known = cli.worktree("known");
    let unknown = cli.worktree("unknown");
    cli.run_env(&known, &[("HERDR_PANE_ID", "wA:pT")], &["up"])
        .success();
    cli.run_env(&unknown, &[("HERDR_PANE_ID", "")], &["up"])
        .success();
    let out = cli
        .run(&known, &["list"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(out).unwrap();
    let rows: Vec<_> = stdout.lines().take(3).collect();
    assert_eq!(
        rows,
        vec![
            format!(
                "{:<28} {:<13} {:<10} {:>5}  {:<5}  OWNER",
                "INSTANCE", "STATE", "IDLE", "SIZE", "PORTS"
            ),
            format!(
                "{:<28} {:<13} {:<10} {:>5}  {:<5}  herdr pane wA:pT",
                "known", "stopped", "", "", ""
            ),
            format!(
                "{:<28} {:<13} {:<10} {:>5}  {:<5}  -",
                "unknown", "stopped", "", "", ""
            ),
        ]
    );
    let out = cli
        .run(&known, &["list", "--json"])
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["instances"][0]["started_by"], "herdr pane wA:pT");
    assert!(
        value["instances"][1]
            .as_object()
            .unwrap()
            .contains_key("started_by")
    );
    assert!(value["instances"][1]["started_by"].is_null());
}

#[test]
fn seed_logs_are_private_and_secret_output_stays_in_the_log() {
    use std::os::unix::fs::PermissionsExt;

    let cli = Cli::with_config(
        r#"
version = 1
[[seed]]
name = "private"
command = "echo portal code ZZTESTCODE42"
"#,
    );
    let wt = cli.worktree("private_seed_log");
    let output = cli.run(&wt, &["up"]).success().get_output().clone();
    let terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!terminal.contains("ZZTESTCODE42"), "{terminal}");

    let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
    let dir = entry.instance_dir.unwrap();
    let log = dir.join("seed-private.log");
    assert!(terminal.contains(&format!("log: {}", log.display())));
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("ZZTESTCODE42")
    );
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn failed_seed_shows_first_error_but_not_raw_output_and_repairs_old_log_mode() {
    use std::os::unix::fs::PermissionsExt;

    let cli = Cli::with_config(
        r#"
version = 1
[[seed]]
name = "broken"
command = "echo portal code ZZTESTCODE42; echo 'Error: expected failure' >&2; exit 7"
"#,
    );
    let wt = cli.worktree("private_failed_seed_log");
    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    let terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!terminal.contains("ZZTESTCODE42"), "{terminal}");
    assert!(
        terminal.contains("first error: Error: expected failure"),
        "{terminal}"
    );

    let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
    let dir = entry.instance_dir.unwrap();
    let log = dir.join("seed-broken.log");
    assert!(terminal.contains(&format!("full output in {}", log.display())));
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("ZZTESTCODE42")
    );
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();

    let rerun = cli.run(&wt, &["up"]).failure().get_output().clone();
    let rerun_terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&rerun.stdout),
        String::from_utf8_lossy(&rerun.stderr)
    );
    assert!(!rerun_terminal.contains("ZZTESTCODE42"), "{rerun_terminal}");
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn seed_timeout_fails_fast_reports_the_log_and_reaps_sleep() {
    let cli = Cli::with_config(
        r#"
version = 1
[[seed]]
name = "slow"
timeout = "1s"
command = "echo $$ > sleep.pid; echo portal code ZZTESTCODE42; exec sleep 30"
"#,
    );
    let wt = cli.worktree("seed_timeout");
    let began = std::time::Instant::now();
    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    assert!(began.elapsed() < std::time::Duration::from_secs(5));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let terminal = format!("{}{}", String::from_utf8_lossy(&output.stdout), stderr);
    let elapsed: f64 = stderr
        .split("seed slow timed out after ")
        .nth(1)
        .and_then(|rest| rest.split('s').next())
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or_else(|| panic!("missing timeout with elapsed seconds: {stderr}"));
    assert!((1.0..5.0).contains(&elapsed), "{stderr}");
    let log = registry_of(&cli)
        .get(&wt)
        .unwrap()
        .unwrap()
        .instance_dir
        .unwrap()
        .join("seed-slow.log");
    assert!(
        terminal.contains(&format!("full output in {}", log.display())),
        "{terminal}"
    );
    assert!(!terminal.contains("ZZTESTCODE42"), "{terminal}");
    assert!(!terminal.contains("last log line:"), "{terminal}");
    assert!(
        stderr
            .contains("raise seeds.slow.timeout in .grove.toml, or check mongo with grove health"),
        "{stderr}"
    );
    let pid: i32 = std::fs::read_to_string(wt.join("sleep.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid).unwrap()).is_err(),
        "sleep {pid} survived"
    );
    assert!(!log.parent().unwrap().join(".seed-slow").exists());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(log.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn seed_timeout_kills_descendants_in_the_seed_process_group() {
    let cli = Cli::with_config(
        r#"
version = 1
[[seed]]
name = "children"
timeout = "1s"
command = "sleep 30 & echo $! > sleep.pid; wait"
"#,
    );
    let wt = cli.worktree("seed_children");
    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    assert!(String::from_utf8_lossy(&output.stderr).contains("seed children timed out"));
    let raw: i32 = std::fs::read_to_string(wt.join("sleep.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pid = rustix::process::Pid::from_raw(raw).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while rustix::process::test_kill_process(pid).is_ok() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        rustix::process::test_kill_process(pid).is_err(),
        "seed child {raw} survived"
    );
}

#[test]
fn cancelling_up_during_seed_kills_its_isolated_process_group() {
    use rustix::process::{Pid, Signal, kill_process_group, test_kill_process};
    use std::os::unix::process::CommandExt;
    for signal in [Signal::INT, Signal::TERM, Signal::HUP] {
        let cli = Cli::with_config(
            "version = 1\n[[seed]]\nname = 'slow'\ncommand = 'echo $$ > seed.pid; exec sleep 30'\n",
        );
        let wt = cli.worktree("cancel_seed");
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"));
        let child = command
            .current_dir(&wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
            .env("GROVE_PORT_RANGE", cli.port_range())
            .args(["up"])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !wt.join("seed.pid").exists() {
            assert!(std::time::Instant::now() < deadline, "seed did not start");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let raw: i32 = std::fs::read_to_string(wt.join("seed.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = Pid::from_raw(raw).unwrap();
        kill_process_group(Pid::from_child(&child), signal).unwrap();
        let output = child.wait_with_output().unwrap();
        let alive = test_kill_process(pid).is_ok();
        if alive {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        assert!(!alive, "seed survived cancellation with {signal:?}");
        assert_eq!(output.status.code(), Some(128 + signal.as_raw()));
    }
}

#[test]
fn service_readiness_reports_progress_while_the_service_starts() {
    let cli = Cli::with_config(&CONFIG.replace(
        "python3 -u -m http.server",
        "sleep 0.3; exec python3 -u -m http.server",
    ));
    let wt = cli.worktree("readiness_progress");
    let output = cli
        .run_env(&wt, &[("GROVE_HEARTBEAT_SECS", "0.05")], &["up"])
        .success()
        .get_output()
        .clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("web: readiness: still waiting (0s)"),
        "{stderr}"
    );
}

/// QA agents killed `grove up --gate` at 25s of a 30s boot. Progress has to reach the
/// terminal while `up` is still waiting, through the up-log tee, not when it exits.
#[test]
fn up_progress_reaches_the_terminal_before_up_finishes_and_ends_with_ready() {
    use std::io::BufRead;
    let cli = Cli::with_config(&CONFIG.replace(
        "python3 -u -m http.server",
        "sleep 2; exec python3 -u -m http.server",
    ));
    let wt = cli.worktree("streamed_progress");
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .args(["up", "--gate"])
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("PATH", cli.client_path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env("GROVE_HEARTBEAT_SECS", "0.2")
        .env("GROVE_LOAD", "0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn up");
    let stderr = child.stderr.take().unwrap();
    let (lines, received) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr).lines() {
            let _ = lines.send(line.unwrap());
        }
    });
    let mut seen = Vec::new();
    loop {
        let line = received
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("no readiness progress: {seen:?}"));
        let beat = line.contains("web: readiness: still waiting (");
        seen.push(line);
        if beat {
            break;
        }
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "progress arrived only after up exited: {seen:?}"
    );
    let output = child.wait_with_output().unwrap();
    reader.join().unwrap();
    assert!(output.status.success(), "{seen:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("grove: ready streamed_progress (")),
        "{stdout}"
    );
    cli.run(&wt, &["down"]).success();
}

#[test]
fn a_slow_setup_reports_progress_at_the_heartbeat() {
    let cli = Cli::with_config("version = 1\n[[service]]\nname = 'web'\nsetup = 'sleep 0.5'\n");
    let wt = cli.worktree("setup_progress");
    let output = cli
        .run_env(&wt, &[("GROVE_HEARTBEAT_SECS", "0.05")], &["up"])
        .success()
        .get_output()
        .clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("web: still installing dependencies (0s)"),
        "{stderr}"
    );
}

#[test]
fn instance_and_setup_locks_report_progress_while_another_up_holds_them() {
    for (file, phase) in [
        ("up.lock", "instance up lock wait"),
        (".setup-web.lock", "web: setup lock wait"),
    ] {
        let cli = Cli::with_config("version = 1\n[[service]]\nname = 'web'\nsetup = 'true'\n");
        let wt = cli.worktree("lock_progress");
        cli.run(&wt, &["status", "--json"]).success();
        let directory = registry_of(&cli)
            .get(&wt)
            .unwrap()
            .unwrap()
            .instance_dir
            .unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        let lock = std::fs::File::create(directory.join(file)).unwrap();
        lock.lock().unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(lock);
        });
        let output = cli
            .run_env(&wt, &[("GROVE_HEARTBEAT_SECS", "0.05")], &["up"])
            .success()
            .get_output()
            .clone();
        holder.join().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("{phase}: still waiting (0s)")),
            "{stderr}"
        );
    }
}

#[test]
fn run_executes_a_command_with_the_instance_environment() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(&wt, &["run", "--", "sh", "-c", "echo $GROVE_PORT_WEB"])
        .success()
        .get_output()
        .stdout
        .clone();

    let printed = String::from_utf8_lossy(&out).trim().to_string();
    assert!(
        printed.parse::<u16>().is_ok(),
        "run must export this instance's ports, got {printed:?}"
    );

    cli.run(&wt, &["down"]).success();
}

#[test]
fn instance_commands_never_list_every_worktree() {
    // `git worktree list` scales with the repo's worktree count — thousands on a busy
    // checkout — so resolving the current instance must not call it.
    use std::os::unix::fs::PermissionsExt;
    let cli = Cli::new();
    let wt = cli.worktree("no_listing");
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    let shim = TempDir::new().unwrap();
    let log = shim.path().join("git.log");
    std::fs::write(
        shim.path().join("git"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real_git.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        shim.path().join("git"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let mut paths = vec![shim.path().to_path_buf()];
    paths.extend(std::env::split_paths(&cli.client_path()));
    let path = std::env::join_paths(paths).unwrap();
    let path = path.to_str().unwrap();

    for args in [
        &["up"][..],
        &["run", "--", "true"],
        &["status"],
        &["restart"],
        &["down"],
    ] {
        cli.run_env(&wt, &[("PATH", path)], args).success();
    }

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("rev-parse"),
        "the shim saw grove's git calls: {calls}"
    );
    assert!(
        !calls.contains("worktree list"),
        "instance commands listed every worktree:\n{calls}"
    );
}

#[test]
fn skill_install_writes_a_skill_agents_can_load() {
    let cli = Cli::new();
    let home = TempDir::new().expect("tempdir");

    Command::cargo_bin("grove")
        .expect("binary")
        .current_dir(&cli.fx.main)
        .env("HOME", home.path())
        .args(["skill", "install"])
        .assert()
        .success();

    let body = std::fs::read_to_string(home.path().join(".claude/skills/grove/SKILL.md"))
        .expect("skill installed to the global skills directory");
    assert!(body.starts_with("---\nname: grove\n"), "{body}");
    assert!(
        body.contains("description:"),
        "a model-invoked skill needs a description to be discoverable"
    );
    // The schema lives in the binary and is reached by pointer, so it cannot drift.
    assert!(body.contains("grove --llm"), "{body}");
    assert!(body.contains("dotenv"), "{body}");
    assert!(body.contains("disable dotenv loading"), "{body}");
    assert!(body.contains("process variables"), "{body}");
    assert!(body.contains("container incarnation"), "{body}");
    // `down` reads as cleanup and reclaims no disk; the skill has to say what it keeps
    // and what frees it, or an agent following it believes the machine is clean.
    assert!(body.contains("keeps"), "{body}");
    assert!(body.contains("git worktree remove"), "{body}");
    assert!(
        !body.contains("[[secrets]]"),
        "the skill must point at the schema rather than restate it"
    );
}

/// Reported from real use: after `down`, `ls` still described the instance as up, which
/// reads as a phantom port conflict when you are deciding whether a port is free.
#[test]
fn ls_reports_a_stopped_instance_as_stopped() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    // The instance's own row, not the whole page: the footer counts what is running on
    // the machine, and matching that would let this test pass on the wrong evidence.
    let row = |cli: &Cli| -> String {
        String::from_utf8_lossy(&cli.run(&wt, &["ls"]).success().get_output().stdout.clone())
            .lines()
            .find(|l| l.contains("feat_search"))
            .expect("the instance must be listed")
            .to_string()
    };

    assert!(row(&cli).contains("running"), "while up: {}", row(&cli));

    cli.run(&wt, &["down"]).success();

    let stopped = row(&cli);
    assert!(
        !stopped.contains("running"),
        "after down, nothing is listening — ls must not claim otherwise: {stopped}"
    );
    assert!(
        stopped.contains("stopped"),
        "the instance should still be listed, but as stopped: {stopped}"
    );
}

/// Two agents independently guessed `grove list` and `grove instances` and got an
/// error before recovering. The names cost nothing to accept.
#[test]
fn ls_answers_to_the_names_agents_actually_guess() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    for name in ["ls", "list", "instances"] {
        cli.run(&wt, &[name])
            .success()
            .stdout(predicates::str::contains("feat_search"));
    }

    cli.run(&wt, &["down"]).success();
}

/// Reported from parallel QA: agents shared agent-browser's default session, so one
/// agent's navigation stole another's tab — and the resulting auth error page reads as
/// an app bug in the wrong instance.
#[test]
fn run_isolates_the_browser_session_per_instance() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(
            &wt,
            &["run", "--", "sh", "-c", "echo $AGENT_BROWSER_SESSION"],
        )
        .success()
        .get_output()
        .stdout
        .clone();

    assert_eq!(String::from_utf8_lossy(&out).trim(), "feat_search");
    cli.run(&wt, &["down"]).success();
}

/// Code that reads `os.environ` before its settings library loads the .env file sees the
/// wrong value otherwise — a backend logged "ENVIRONMENT not set, defaulting to production"
/// while ENVIRONMENT=test sat on line 8 of the file grove had just written.
#[test]
fn the_instance_overrides_are_in_the_environment_not_only_the_file() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(&wt, &["run", "--", "sh", "-c", "echo $INSTANCE:$API_URL"])
        .success()
        .get_output()
        .stdout
        .clone();

    let printed = String::from_utf8_lossy(&out).trim().to_string();
    assert!(
        printed.starts_with("feat_search:http://localhost:"),
        "{printed}"
    );
    cli.run(&wt, &["down"]).success();
}

/// The project was called treeish until 0.1.1. Leaving its skill installed means agents
/// see two skills describing the same tool, one of them naming a binary that is gone.
#[test]
fn skill_install_removes_the_skill_from_the_old_name() {
    let cli = Cli::new();
    let home = TempDir::new().expect("tempdir");
    let stale = home.path().join(".claude/skills/treeish");
    std::fs::create_dir_all(&stale).expect("mkdir");
    std::fs::write(stale.join("SKILL.md"), "---\nname: treeish\n---\n").expect("stale skill");

    let out = Command::cargo_bin("grove")
        .expect("binary")
        .current_dir(&cli.fx.main)
        .env("HOME", home.path())
        .args(["skill", "install"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    assert!(!stale.exists(), "the treeish skill directory must be gone");
    assert!(
        home.path().join(".claude/skills/grove/SKILL.md").exists(),
        "the grove skill must be installed"
    );
    assert!(
        String::from_utf8_lossy(&out).contains("treeish"),
        "say what was removed rather than deleting silently"
    );
}

/// Every agent in a parallel batch hit `403 organization_not_found` and wrote its own
/// seed script, because a fresh per-instance database has no organisation row. Seeding
/// belongs to the instance, once, declared in the config.
const SEEDED_CONFIG: &str = r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]
API_URL = "http://localhost:{{ port.web }}"

[[seed]]
name = "org"
command = "echo $GROVE_SLUG >> seeded.log"

[[seed]]
name = "fixture"
if_exists = "fixtures/absent.archive"
command = "echo ran >> fixture.log"

[[service]]
name = "web"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }
"#;

#[test]
fn seeds_run_once_per_instance_and_skip_when_their_fixture_is_absent() {
    let cli = Cli::with_config(SEEDED_CONFIG);
    let wt = cli.worktree("feat_search");

    cli.run(&wt, &["up"]).success();
    let seeded = wt.join("seeded.log");
    assert_eq!(
        std::fs::read_to_string(&seeded).expect("seed must have run"),
        "feat_search\n",
        "the seed runs with the instance environment"
    );
    assert!(
        !wt.join("fixture.log").exists(),
        "a seed guarded by a missing path must be skipped, not run"
    );

    // A second `up` must not re-seed; that is the difference between provisioning and
    // a command you run every time.
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(&seeded).expect("read"),
        "feat_search\n"
    );

    cli.run(&wt, &["down"]).success();
}

#[test]
fn seed_force_reruns_without_reinstalling_anything() {
    let cli = Cli::with_config(SEEDED_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(&wt, &["seed", "--force"])
        .success()
        .get_output()
        .stdout
        .clone();

    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("read"),
        "feat_search\nfeat_search\n"
    );
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("org"), "{stdout}");
    assert!(
        stdout.contains("skipped"),
        "the guarded seed should say why it did nothing: {stdout}"
    );

    cli.run(&wt, &["down"]).success();
}

fn resource_seed_config(port: u16, command: &str) -> String {
    format!(
        r#"
version = 1

[[resource]]
name = "mongo"
kind = "docker-shared"
image = "mongo:8"
port = {port}

[[seed]]
name = "org"
command = "{command}"
"#
    )
}

fn seed_marker(root: &Path) -> std::path::PathBuf {
    fn find(dir: &Path) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(dir).ok()? {
            let path = entry.ok()?.path();
            if path.file_name().and_then(|name| name.to_str()) == Some(".seed-org") {
                return Some(path);
            }
            if path.is_dir()
                && let Some(found) = find(&path)
            {
                return Some(found);
            }
        }
        None
    }
    find(root).expect("seed marker")
}

#[test]
fn seed_marker_is_invalidated_when_a_managed_resource_is_recreated() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(
        &resource_seed_config(port, "echo $GROVE_SLUG >> seeded.log"),
        "mongo-generation-a",
    );
    let wt = cli.worktree("feat_search");

    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("seed log"),
        "feat_search\n"
    );

    cli.docker.as_ref().expect("fake docker").set_container(
        "mongo-generation-b",
        true,
        0,
        Some((NOFILE_LIMIT, NOFILE_LIMIT)),
    );
    let output = cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("seed log"),
        "feat_search\nfeat_search\n"
    );
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("resource mongo was recreated"), "{stderr}");
}

#[test]
fn a_matching_legacy_seed_marker_migrates_without_rerunning() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let command = "echo $GROVE_SLUG >> seeded.log";
    let cli = Cli::with_fake_docker(&resource_seed_config(port, command), "mongo-generation-a");
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let marker = seed_marker(cli.state.path());
    std::fs::write(&marker, command).expect("write legacy marker");

    cli.run(&wt, &["up"]).success();

    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("seed log"),
        "feat_search\n"
    );
    let migrated: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(marker).expect("read migrated marker"))
            .expect("marker should migrate to json");
    assert_eq!(migrated["resources"]["mongo"], "mongo-generation-a");
}

#[test]
fn changing_a_seed_command_invalidates_its_marker() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(
        &resource_seed_config(port, "echo first >> seeded.log"),
        "mongo-generation-a",
    );
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    std::fs::write(
        wt.join(".grove.toml"),
        resource_seed_config(port, "echo second >> seeded.log"),
    )
    .expect("change seed command");

    let output = cli.run(&wt, &["up"]).success();

    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("seed log"),
        "first\nsecond\n"
    );
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("command changed"), "{stderr}");
}

#[test]
fn a_malformed_structured_seed_marker_is_not_trusted() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(
        &resource_seed_config(port, "echo $GROVE_SLUG >> seeded.log"),
        "mongo-generation-a",
    );
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    std::fs::write(seed_marker(cli.state.path()), "{not valid json").expect("corrupt seed marker");

    let output = cli.run(&wt, &["up"]).success();

    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("seed log"),
        "feat_search\nfeat_search\n"
    );
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("seed marker was invalid"), "{stderr}");
}

#[test]
fn an_unobservable_resource_does_not_invalidate_a_seed_marker() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(
        &resource_seed_config(port, "echo $GROVE_SLUG >> seeded.log"),
        "mongo-generation-a",
    );
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    cli.docker
        .as_ref()
        .expect("fake docker")
        .set_unreadable_inspect();

    cli.run(&wt, &["up"]).success();

    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("seed log"),
        "feat_search\n",
        "a Docker observation failure is not evidence that the datastore was recreated"
    );
}

/// A deleted worktree cannot be `cd`-ed into, so `down` can never reach it — its services
/// keep running and its ports stay reserved with nothing left to release them.
#[test]
fn prune_reclaims_instances_whose_worktree_is_gone() {
    let cli = Cli::new();
    let doomed = cli.worktree("fix_login");
    let alive = cli.worktree("feat_search");
    cli.run(&doomed, &["up"]).success();
    cli.run(&alive, &["up"]).success();

    let port_of = |wt: &Path| -> u16 {
        std::fs::read_to_string(wt.join("backend/.env.local"))
            .expect("env")
            .lines()
            .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
            .expect("API_URL")
            .parse()
            .expect("port")
    };
    let (gone_port, kept_port) = (port_of(&doomed), port_of(&alive));

    std::fs::remove_dir_all(&doomed).expect("delete the worktree");
    let out = cli
        .run(&alive, &["prune"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    assert!(
        stdout.contains("fix_login"),
        "must name what it reclaimed: {stdout}"
    );
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        ureq::get(format!("http://127.0.0.1:{gone_port}/"))
            .call()
            .is_err(),
        "the orphan's service is still listening on {gone_port}"
    );
    assert!(
        ureq::get(format!("http://127.0.0.1:{kept_port}/"))
            .call()
            .is_ok(),
        "prune stopped a live instance"
    );

    let listed = String::from_utf8_lossy(
        &cli.run(&alive, &["ls"])
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .into_owned();
    assert!(!listed.contains("fix_login"), "{listed}");
    assert!(listed.contains("feat_search"), "{listed}");

    cli.run(&alive, &["down"]).success();
}

/// What a merged PR left on the mac: `git worktree remove` ran, then a dev server wrote
/// its prebundle cache back, so the directory exists but is no git worktree.
fn leave_husk(cli: &Cli, wt: &Path) {
    common::git(
        &cli.fx.main,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    std::fs::create_dir_all(wt.join("node_modules/.vite/deps")).expect("husk");
    std::fs::write(wt.join("node_modules/.vite/deps/_metadata.json"), "{}").expect("husk file");
}

#[test]
fn a_husk_worktree_is_listed_and_reported_as_orphaned() {
    let cli = Cli::new();
    let husk = cli.worktree("qa_husk");
    let live = cli.worktree("feat_search");
    cli.run(&husk, &["up"]).success();
    cli.run(&husk, &["down"]).success();
    cli.run(&live, &["up"]).success();
    leave_husk(&cli, &husk);

    let listed = String::from_utf8_lossy(&cli.run(&live, &["ls"]).success().get_output().stdout)
        .into_owned();
    let row = |slug: &str| {
        listed
            .lines()
            .find(|line| line.starts_with(slug))
            .unwrap_or_else(|| panic!("no {slug} row: {listed}"))
            .to_string()
    };
    assert!(row("qa_husk").contains("orphaned"), "{listed}");
    assert!(row("feat_search").contains("running"), "{listed}");
    assert!(
        listed.contains("1 orphaned") && listed.contains("`grove prune`"),
        "{listed}"
    );

    let json: serde_json::Value = serde_json::from_slice(
        &cli.run(&live, &["ls", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("ls json");
    let orphaned = |slug: &str| {
        json["instances"]
            .as_array()
            .expect("instances")
            .iter()
            .find(|i| i["slug"] == slug)
            .unwrap_or_else(|| panic!("no {slug}: {json}"))["orphaned"]
            .clone()
    };
    assert_eq!(orphaned("qa_husk"), serde_json::json!(true), "{json}");
    assert_eq!(orphaned("feat_search"), serde_json::json!(false), "{json}");

    // Asked by name, from anywhere, including from inside the husk itself.
    for cwd in [&live, &husk, &husk.join("node_modules")] {
        let status = cli.run(cwd, &["status", "qa_husk"]).success();
        let out = String::from_utf8_lossy(&status.get_output().stdout).into_owned();
        let err = String::from_utf8_lossy(&status.get_output().stderr).into_owned();
        assert!(
            out.contains("orphaned")
                && out.contains("is no longer a git worktree")
                && out.contains("grove prune qa_husk"),
            "{out}{err}"
        );
        assert!(!err.contains("not a git repository"), "{err}");
    }
    let out = cli
        .run(&husk.join("node_modules"), &["status"])
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(
        String::from_utf8_lossy(&out).contains("grove prune qa_husk"),
        "{}",
        String::from_utf8_lossy(&out)
    );
    let status: serde_json::Value = serde_json::from_slice(
        &cli.run(&live, &["status", "qa_husk", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("status json");
    assert_eq!(status["orphaned"], true, "{status}");
    assert_eq!(status["fix"], "grove prune qa_husk", "{status}");

    // `prune` used to send this to `down`, which then failed on the same git resolve.
    let down = cli.run(&live, &["down", "qa_husk"]).failure();
    let err = String::from_utf8_lossy(&down.get_output().stderr).into_owned();
    assert!(
        err.contains("orphaned") && err.contains("`grove prune qa_husk`"),
        "{err}"
    );
    assert!(!err.contains("not a git repository"), "{err}");

    let health = cli.run(&live, &["health"]);
    let health = String::from_utf8_lossy(&health.get_output().stdout).into_owned();
    assert!(
        health.contains("1 orphaned instance: qa_husk") && health.contains("grove prune"),
        "{health}"
    );

    assert!(registry_of(&cli).get(&husk).expect("get").is_some());
    cli.run(&live, &["down"]).success();
}

#[test]
fn prune_reclaims_a_husk_left_after_git_removed_the_worktree() {
    let cli = Cli::new();
    let husk = cli.worktree("qa_husk");
    let live = cli.worktree("feat_search");
    cli.run(&husk, &["up"]).success();
    cli.run(&live, &["up"]).success();
    let port: u16 = std::fs::read_to_string(husk.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");
    assert!(
        ureq::get(format!("http://127.0.0.1:{port}/"))
            .call()
            .is_ok()
    );
    // Services still up when git removed the tree: prune must stop them, not just forget.
    leave_husk(&cli, &husk);

    let dry = cli.run(&live, &["prune", "--dry-run"]).success();
    let dry = String::from_utf8_lossy(&dry.get_output().stdout).into_owned();
    assert!(
        dry.contains("would reclaim") && dry.contains("qa_husk"),
        "{dry}"
    );
    assert!(!dry.contains("feat_search"), "{dry}");
    assert!(registry_of(&cli).get(&husk).expect("get").is_some());

    let rejected = cli.run(&cli.fx.main, &["prune", "feat_search"]).failure();
    let err = String::from_utf8_lossy(&rejected.get_output().stderr).into_owned();
    assert!(
        err.contains("`feat_search` still has its worktree at") && err.contains("grove down"),
        "{err}"
    );

    let pruned = cli.run(&cli.fx.main, &["prune", "qa_husk"]).success();
    let out = String::from_utf8_lossy(&pruned.get_output().stdout).into_owned();
    assert!(out.contains("qa_husk"), "{out}");
    assert!(registry_of(&cli).get(&husk).expect("get").is_none());
    assert!(registry_of(&cli).get(&live).expect("get").is_some());
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        ureq::get(format!("http://127.0.0.1:{port}/"))
            .call()
            .is_err(),
        "the husk's service is still listening on {port}"
    );
    assert!(
        husk.join("node_modules/.vite/deps/_metadata.json").exists(),
        "prune must not delete files it did not create"
    );

    cli.run(&live, &["down"]).success();
}

#[test]
fn prune_says_so_when_there_is_nothing_to_reclaim() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");

    cli.run(&wt, &["prune"])
        .success()
        .stdout(predicates::str::contains("nothing"));
}

#[test]
fn prune_by_name_reclaims_only_the_selected_orphan() {
    let cli = Cli::new();
    let first = cli.worktree("deleted_first");
    let second = cli.worktree("deleted_second");
    for wt in [&first, &second] {
        cli.run(wt, &["up"]).success();
        cli.run(wt, &["down"]).success();
        std::fs::remove_dir_all(wt).expect("delete the worktree");
    }

    let out = cli
        .run(&cli.fx.main, &["prune", "deleted_first"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out);
    assert!(stdout.contains("deleted_first"), "{stdout}");
    assert!(!stdout.contains("deleted_second"), "{stdout}");
    assert!(registry_of(&cli).get(&first).expect("get").is_none());
    assert!(registry_of(&cli).get(&second).expect("get").is_some());

    let remaining = cli
        .run(&cli.fx.main, &["prune", "--dry-run"])
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(String::from_utf8_lossy(&remaining).contains("deleted_second"));
}

#[test]
fn prune_rejects_live_selector_before_reclaiming_any_orphan() {
    let cli = Cli::new();
    let live = cli.worktree("live_instance");
    let orphan = cli.worktree("already_orphaned");
    cli.run(&live, &["up"]).success();
    cli.run(&orphan, &["up"]).success();
    cli.run(&orphan, &["down"]).success();
    std::fs::remove_dir_all(&orphan).expect("delete orphan worktree");

    let output = cli.run(&cli.fx.main, &["prune", "live_instance"]).failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(
        stderr.contains("`live_instance` still has its worktree at"),
        "{stderr}"
    );
    assert!(stderr.contains("grove down"), "{stderr}");
    assert!(registry_of(&cli).get(&orphan).expect("get").is_some());

    cli.run(&live, &["down"]).success();
}

#[test]
fn prune_rejects_unknown_selector_without_reclaiming_orphans() {
    let cli = Cli::new();
    let orphan = cli.worktree("already_orphaned");
    cli.run(&orphan, &["up"]).success();
    cli.run(&orphan, &["down"]).success();
    std::fs::remove_dir_all(&orphan).expect("delete orphan worktree");

    let output = cli
        .run(&cli.fx.main, &["prune", "does_not_exist"])
        .failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("does_not_exist"), "{stderr}");
    assert!(stderr.contains("`grove ls`"), "{stderr}");
    assert!(registry_of(&cli).get(&orphan).expect("get").is_some());
}

#[test]
fn prune_dry_run_with_selector_lists_only_that_orphan() {
    let cli = Cli::new();
    let first = cli.worktree("dry_run_first");
    let second = cli.worktree("dry_run_second");
    for wt in [&first, &second] {
        cli.run(wt, &["up"]).success();
        cli.run(wt, &["down"]).success();
        std::fs::remove_dir_all(wt).expect("delete the worktree");
    }

    let out = cli
        .run(
            &cli.fx.main,
            &[
                "prune",
                "--worktree",
                first.to_str().expect("worktree path"),
                "--dry-run",
            ],
        )
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out);
    assert!(stdout.contains("dry_run_first"), "{stdout}");
    assert!(!stdout.contains("dry_run_second"), "{stdout}");
    assert!(registry_of(&cli).get(&first).expect("get").is_some());
    assert!(registry_of(&cli).get(&second).expect("get").is_some());
}

/// A `t3 thread list --json` fixture naming each worktree with its thread's status and
/// whether it is settled, in the shape t3 will print once the list carries worktree paths.
fn threads_fixture(cli: &Cli, name: &str, threads: &[(&Path, &str, bool)]) -> String {
    let items: Vec<serde_json::Value> = threads
        .iter()
        .enumerate()
        .map(|(i, (worktree, status, settled))| {
            serde_json::json!({
                "threadId": format!("thread-{i}"),
                "projectId": "project",
                "title": "work",
                "status": status,
                "settled": settled,
                "updatedAt": "2026-12-01T00:00:00Z",
                "worktreePath": worktree,
            })
        })
        .collect();
    let path = cli.state.path().join(name);
    std::fs::write(&path, serde_json::to_string(&items).unwrap()).expect("threads fixture");
    path.to_string_lossy().into_owned()
}

/// A `gh pr list --json` fixture: one PR per (worktree, state), headed at the
/// worktree's current commit on the branch named after it.
fn prs_fixture(cli: &Cli, prs: &[(&Path, &str)]) -> String {
    let items: Vec<serde_json::Value> = prs
        .iter()
        .enumerate()
        .map(|(i, (worktree, state))| {
            serde_json::json!({
                "number": i + 1,
                "state": state,
                "headRefName": worktree.file_name().unwrap().to_str().unwrap(),
                "headRefOid": common::git(worktree, &["rev-parse", "HEAD"]).trim(),
                "isCrossRepository": false,
            })
        })
        .collect();
    let path = cli.state.path().join("prs.json");
    std::fs::write(&path, serde_json::to_string(&items).unwrap()).expect("prs fixture");
    path.to_string_lossy().into_owned()
}

fn stopped_instance(cli: &Cli, slug: &str) -> std::path::PathBuf {
    let wt = cli.worktree(slug);
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["down"]).success();
    wt
}

fn stdout_of(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

#[test]
fn prune_forgets_stopped_instances_whose_work_is_done_and_keeps_their_worktrees() {
    let cli = Cli::new();
    let settled = stopped_instance(&cli, "settled_work");
    let merged = stopped_instance(&cli, "merged_work");
    let ongoing = stopped_instance(&cli, "ongoing_work");
    let orphan = stopped_instance(&cli, "deleted_work");
    std::fs::remove_dir_all(&orphan).expect("delete the worktree");
    // Uncommitted and unpushed work blocks only removing a worktree, never forgetting it.
    std::fs::write(settled.join("notes.txt"), "draft\n").expect("dirty file");
    common::git(&settled, &["commit", "--allow-empty", "-m", "local only"]);

    let threads = threads_fixture(
        &cli,
        "threads.json",
        &[
            (&settled, "completed", true),
            (&ongoing, "completed", false),
            (&merged, "completed", true),
            (&merged, "completed", false),
        ],
    );
    let prs = prs_fixture(&cli, &[(&merged, "MERGED"), (&ongoing, "OPEN")]);
    let env = [
        ("GROVE_T3_THREADS", threads.as_str()),
        ("GROVE_GH_PRS", prs.as_str()),
    ];

    let dry = stdout_of(
        &cli.run_env(&cli.fx.main, &env, &["prune", "--dry-run"])
            .success(),
    );
    let line = |out: &str, slug: &str| {
        out.lines()
            .find(|l| l.contains(slug))
            .map(str::to_owned)
            .unwrap_or_default()
    };
    assert!(
        line(&dry, "settled_work").contains("would reclaim")
            && line(&dry, "settled_work").contains("settled t3 thread; worktree kept"),
        "{dry}"
    );
    assert!(
        line(&dry, "deleted_work").contains("orphaned: worktree no longer exists"),
        "{dry}"
    );
    // One of its two threads is still open, so the merged PR does not count.
    assert!(!dry.contains("merged_work"), "{dry}");
    assert!(!dry.contains("ongoing_work"), "{dry}");
    assert!(dry.contains("1 orphaned, 1 done"), "{dry}");
    for wt in [&settled, &merged, &ongoing, &orphan] {
        assert!(registry_of(&cli).get(wt).expect("get").is_some(), "{dry}");
    }

    // With no thread naming it, the merged PR alone is evidence enough.
    let threads = threads_fixture(
        &cli,
        "threads.json",
        &[
            (&settled, "completed", true),
            (&ongoing, "completed", false),
        ],
    );
    let env = [
        ("GROVE_T3_THREADS", threads.as_str()),
        ("GROVE_GH_PRS", prs.as_str()),
    ];
    let out = stdout_of(&cli.run_env(&cli.fx.main, &env, &["prune"]).success());
    assert!(
        line(&out, "merged_work").contains("pr #1 merged; worktree kept"),
        "{out}"
    );
    assert!(line(&out, "settled_work").contains("reclaimed"), "{out}");
    assert!(!out.contains("ongoing_work"), "{out}");
    let registry = registry_of(&cli);
    assert!(registry.get(&settled).expect("get").is_none());
    assert!(registry.get(&merged).expect("get").is_none());
    assert!(registry.get(&orphan).expect("get").is_none());
    assert!(registry.get(&ongoing).expect("get").is_some());
    assert!(settled.join("notes.txt").exists() && merged.exists() && ongoing.exists());
}

#[test]
fn prune_never_counts_a_missing_thread_or_unreachable_t3_as_done() {
    let cli = Cli::new();
    let unknown = stopped_instance(&cli, "nobody_names_it");
    let orphan = stopped_instance(&cli, "deleted_work");
    std::fs::remove_dir_all(&orphan).expect("delete the worktree");
    let missing = cli.state.path().join("no-such-file.json");
    let missing = missing.to_str().unwrap();

    let pruned = cli
        .run_env(&cli.fx.main, &[("GROVE_T3_THREADS", missing)], &["prune"])
        .success();
    let out = stdout_of(&pruned);
    let err = String::from_utf8_lossy(&pruned.get_output().stderr).into_owned();
    assert!(
        out.contains("deleted_work") && !out.contains("nobody_names_it"),
        "{out}"
    );
    assert!(err.contains("settled t3 threads not checked"), "{err}");
    assert!(registry_of(&cli).get(&unknown).expect("get").is_some());
}

#[test]
fn prune_leaves_running_and_busy_instances_whose_thread_is_settled() {
    let cli = Cli::new();
    let running = cli.worktree("running_work");
    cli.run(&running, &["up"]).success();
    let busy = stopped_instance(&cli, "busy_work");
    let threads = threads_fixture(
        &cli,
        "threads.json",
        &[(&running, "completed", true), (&busy, "completed", true)],
    );
    let env = [("GROVE_T3_THREADS", threads.as_str())];
    let mut holder = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&busy)
        .spawn()
        .expect("spawn holder");

    let out = stdout_of(&cli.run_env(&cli.fx.main, &env, &["prune"]).success());
    assert!(!out.contains("running_work"), "{out}");
    assert!(
        out.contains("skip busy_work") && out.contains(&format!("pid {}", holder.id())),
        "{out}"
    );
    for (slug, wt) in [("running_work", &running), ("busy_work", &busy)] {
        assert!(registry_of(&cli).get(wt).expect("get").is_some(), "{out}");
        let rejected = cli.run_env(&cli.fx.main, &env, &["prune", slug]).failure();
        let err = String::from_utf8_lossy(&rejected.get_output().stderr).into_owned();
        assert!(err.contains("still has its worktree at"), "{err}");
        assert!(registry_of(&cli).get(wt).expect("get").is_some(), "{err}");
    }

    holder.kill().expect("kill holder");
    holder.wait().expect("reap holder");
    let out = stdout_of(
        &cli.run_env(&cli.fx.main, &env, &["prune", "busy_work"])
            .success(),
    );
    assert!(out.contains("reclaimed busy_work"), "{out}");
    cli.run(&running, &["down"]).success();
}

#[test]
fn prune_worktrees_removes_only_safe_done_worktrees() {
    let cli = Cli::new();
    let safe = stopped_instance(&cli, "safe_work");
    let dirty = stopped_instance(&cli, "dirty_work");
    let unpushed = stopped_instance(&cli, "unpushed_work");
    let remote = cli.state.path().join("remote.git");
    common::git(&cli.fx.main, &["init", "--bare", remote.to_str().unwrap()]);
    common::git(
        &cli.fx.main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    for (wt, branch) in [
        (&safe, "safe_work"),
        (&dirty, "dirty_work"),
        (&unpushed, "unpushed_work"),
    ] {
        common::git(wt, &["push", "-u", "origin", branch]);
    }
    std::fs::write(dirty.join("notes.txt"), "draft\n").expect("dirty file");
    common::git(&unpushed, &["commit", "--allow-empty", "-m", "local only"]);
    let threads = threads_fixture(
        &cli,
        "threads.json",
        &[
            (&safe, "completed", true),
            (&dirty, "completed", true),
            (&unpushed, "completed", true),
        ],
    );
    let env = [("GROVE_T3_THREADS", threads.as_str())];

    let dry = stdout_of(
        &cli.run_env(&cli.fx.main, &env, &["prune", "--worktrees", "--dry-run"])
            .success(),
    );
    assert!(dry.contains("worktree would be removed"), "{dry}");
    assert!(dry.contains("worktree kept: uncommitted changes"), "{dry}");
    assert!(dry.contains("worktree kept: unpushed commits"), "{dry}");
    for wt in [&safe, &dirty, &unpushed] {
        assert!(wt.exists(), "{dry}");
        assert!(registry_of(&cli).get(wt).expect("get").is_some(), "{dry}");
    }

    let out = stdout_of(
        &cli.run_env(&cli.fx.main, &env, &["prune", "--worktrees"])
            .success(),
    );
    assert!(out.contains("worktree removed"), "{out}");
    assert!(!safe.exists(), "{out}");
    assert!(
        dirty.join("notes.txt").exists() && unpushed.exists(),
        "{out}"
    );
    for wt in [&safe, &dirty, &unpushed] {
        assert!(registry_of(&cli).get(wt).expect("get").is_none(), "{out}");
    }
    let listed = common::git(&cli.fx.main, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("safe_work"), "{listed}");
}

#[test]
fn prune_by_name_takes_a_done_instance_and_refuses_one_not_done() {
    let cli = Cli::new();
    let done = stopped_instance(&cli, "done_work");
    let open = stopped_instance(&cli, "open_work");
    let orphan = stopped_instance(&cli, "deleted_work");
    std::fs::remove_dir_all(&orphan).expect("delete the worktree");
    let threads = threads_fixture(
        &cli,
        "threads.json",
        &[(&done, "completed", true), (&open, "completed", false)],
    );
    let env = [("GROVE_T3_THREADS", threads.as_str())];

    let rejected = cli
        .run_env(
            &cli.fx.main,
            &env,
            &["prune", "deleted_work", "done_work", "open_work"],
        )
        .failure();
    let err = String::from_utf8_lossy(&rejected.get_output().stderr).into_owned();
    assert!(
        err.contains("`open_work` still has its worktree at") && err.contains("not settled"),
        "{err}"
    );
    for wt in [&done, &open, &orphan] {
        assert!(registry_of(&cli).get(wt).expect("get").is_some(), "{err}");
    }

    let out = stdout_of(
        &cli.run_env(&cli.fx.main, &env, &["prune", "deleted_work", "done_work"])
            .success(),
    );
    assert!(
        out.contains("deleted_work") && out.contains("done_work"),
        "{out}"
    );
    assert!(out.contains("worktree kept"), "{out}");
    assert!(registry_of(&cli).get(&done).expect("get").is_none());
    assert!(registry_of(&cli).get(&orphan).expect("get").is_none());
    assert!(registry_of(&cli).get(&open).expect("get").is_some());
    assert!(done.exists());
}

#[test]
fn prune_keeps_the_store_entry_of_a_forgotten_instance_whose_worktree_remains() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let done = cli.worktree("done_work");
    std::fs::write(done.join("package-lock.json"), "lockfile B\n").expect("edit lockfile");
    cli.run(&done, &["up"]).success();
    cli.run(&done, &["down"]).success();
    let key = registry_of(&cli)
        .get(&done)
        .expect("get")
        .expect("entry")
        .cache_keys
        .get("web")
        .cloned()
        .expect("key recorded");
    let threads = threads_fixture(&cli, "threads.json", &[(&done, "completed", true)]);

    let out = stdout_of(
        &cli.run_env(
            &cli.fx.main,
            &[("GROVE_T3_THREADS", threads.as_str())],
            &["prune"],
        )
        .success(),
    );
    assert!(out.contains("reclaimed done_work"), "{out}");
    assert!(registry_of(&cli).get(&done).expect("get").is_none());
    assert!(
        cli.state.path().join("store").join(&key).exists(),
        "a kept worktree still uses its store entry: {out}"
    );
}

/// `ls` used to reap, which discarded the pids of a deleted worktree's services without
/// stopping them — leaving processes on the machine that grove could never reach again.
/// Listing is a read; reclaiming belongs to `prune`.
#[test]
fn ls_reports_an_orphan_rather_than_quietly_forgetting_it() {
    let cli = Cli::new();
    let doomed = cli.worktree("fix_login");
    cli.run(&doomed, &["up"]).success();
    std::fs::remove_dir_all(&doomed).expect("delete the worktree");

    let listed = String::from_utf8_lossy(
        &cli.run(&cli.fx.main, &["ls"])
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .into_owned();

    assert!(
        listed.contains("fix_login"),
        "the instance must stay listed until something stops it: {listed}"
    );
    assert!(
        listed.contains("orphan"),
        "and be marked so the state is obvious: {listed}"
    );

    // Still reclaimable, which is the whole point of not having forgotten it.
    cli.run(&cli.fx.main, &["prune"])
        .success()
        .stdout(predicates::str::contains("fix_login"));
}

/// The natural reach after editing a service that does not hot-reload. Today that means
/// `down && up`, which also stops everything else in the instance.
#[test]
fn restart_replaces_one_service_and_leaves_the_rest_alone() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let pid_of = |name: &str| -> u64 {
        let out = cli
            .run(&wt, &["status", "--json"])
            .success()
            .get_output()
            .stdout
            .clone();
        let v: serde_json::Value = serde_json::from_slice(&out).expect("json");
        v["services"][name]["pid"]
            .as_u64()
            .expect("a pid in status")
    };
    let before = pid_of("web");

    cli.run(&wt, &["restart", "web"]).success();

    let after = pid_of("web");
    assert_ne!(before, after, "restart must actually replace the process");

    // And it is serving again, not merely respawned.
    let port: u16 = std::fs::read_to_string(wt.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");
    assert!(
        ureq::get(format!("http://127.0.0.1:{port}/"))
            .call()
            .is_ok()
    );

    cli.run(&wt, &["down"]).success();
}

const TWO_SERVICES: &str = r#"
version = 1

[ports]
names = ["web", "api"]

[[service]]
name = "web"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }

[[service]]
name = "api"
command = "python3 -u -m http.server {{ port.api }}"
ready = { http = "http://127.0.0.1:{{ port.api }}/", timeout = "30s" }
"#;

fn pids_of(cli: &Cli, wt: &Path) -> serde_json::Value {
    let out = cli
        .run(wt, &["status", "--json"])
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice::<serde_json::Value>(&out).expect("json")["services"].clone()
}

/// `grove status` recommends `grove restart <a> <b>` for several stale services, so the
/// command must accept several names and replace exactly those, in the order given.
#[test]
fn restart_accepts_several_services_and_stops_them_in_the_order_given() {
    let cli = Cli::with_config(TWO_SERVICES);
    let wt = cli.worktree("feat_multi");
    cli.run(&wt, &["up"]).success();
    let before = pids_of(&cli, &wt);

    let restarted = cli.run(&wt, &["restart", "web", "api"]).success();
    let stdout = String::from_utf8_lossy(&restarted.get_output().stdout).into_owned();
    let web = stdout.find("stopped web").expect("web stopped");
    let api = stdout.find("stopped api").expect("api stopped");
    assert!(web < api, "stopped in the order given: {stdout}");

    let after = pids_of(&cli, &wt);
    assert_ne!(before["web"]["pid"], after["web"]["pid"], "web replaced");
    assert_ne!(before["api"]["pid"], after["api"]["pid"], "api replaced");

    cli.run(&wt, &["down"]).success();
}

#[test]
fn restart_with_several_names_leaves_unnamed_services_alone() {
    let cli = Cli::with_config(TWO_SERVICES);
    let wt = cli.worktree("feat_subset");
    cli.run(&wt, &["up"]).success();
    let before = pids_of(&cli, &wt);

    cli.run(&wt, &["restart", "api"]).success();

    let after = pids_of(&cli, &wt);
    assert_eq!(before["web"]["pid"], after["web"]["pid"], "web untouched");
    assert_ne!(before["api"]["pid"], after["api"]["pid"], "api replaced");

    cli.run(&wt, &["down"]).success();
}

#[test]
fn restart_with_no_names_still_restarts_everything() {
    let cli = Cli::with_config(TWO_SERVICES);
    let wt = cli.worktree("feat_all");
    cli.run(&wt, &["up"]).success();
    let before = pids_of(&cli, &wt);

    cli.run(&wt, &["restart"]).success();

    let after = pids_of(&cli, &wt);
    assert_ne!(before["web"]["pid"], after["web"]["pid"]);
    assert_ne!(before["api"]["pid"], after["api"]["pid"]);

    cli.run(&wt, &["down"]).success();
}

/// A typo in the second name must not leave the first one already stopped.
#[test]
fn restart_with_an_unknown_name_fails_listing_the_valid_names_and_stops_nothing() {
    let cli = Cli::with_config(TWO_SERVICES);
    let wt = cli.worktree("feat_typo");
    cli.run(&wt, &["up"]).success();
    let before = pids_of(&cli, &wt);

    let failed = cli.run(&wt, &["restart", "web", "wbe"]).failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(stderr.contains("wbe"), "names the bad service: {stderr}");
    assert!(
        stderr.contains("web") && stderr.contains("api"),
        "lists the valid names: {stderr}"
    );

    assert_eq!(before, pids_of(&cli, &wt), "nothing was stopped");

    cli.run(&wt, &["down"]).success();
}

/// Round trip: whatever `status` tells the user to type must be accepted as typed.
#[test]
fn the_restart_command_status_prints_for_two_stale_services_runs() {
    let cli = Cli::with_config(TWO_SERVICES);
    let wt = cli.worktree("feat_hint");
    cli.run(&wt, &["up"]).success();

    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(wt.join("README.md"), "changed\n").expect("edit");

    let status = cli.run(&wt, &["status"]).success();
    let stdout = String::from_utf8_lossy(&status.get_output().stdout).into_owned();
    let hint = stdout
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("grove restart"))
        .unwrap_or_else(|| panic!("status must print a restart command: {stdout}"));
    let args: Vec<&str> = hint.split_whitespace().skip(1).collect();
    assert_eq!(args.len(), 3, "restart plus both stale services: {hint}");

    cli.run(&wt, &args).success();

    cli.run(&wt, &["down"]).success();
}

/// The failure that nearly produced a false bug report: a service started before your
/// last edit keeps serving the old code, and nothing says so.
#[test]
fn status_warns_when_a_service_predates_the_newest_source_change() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let clean = String::from_utf8_lossy(
        &cli.run(&wt, &["status"])
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .into_owned();
    assert!(!clean.contains("stale"), "nothing edited yet: {clean}");

    // Edit a tracked source file, the way you would mid-ticket.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(wt.join("README.md"), "changed\n").expect("edit");

    let warned = String::from_utf8_lossy(
        &cli.run(&wt, &["status"])
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .into_owned();
    assert!(
        warned.contains("stale"),
        "a service older than the newest edit must be flagged: {warned}"
    );
    assert!(
        warned.contains("grove restart"),
        "and say how to fix it: {warned}"
    );

    cli.run(&wt, &["down"]).success();
}

/// `logs` replayed the whole build first, so its head showed dependency resolution rather
/// than the service booting.
#[test]
fn logs_can_show_only_this_run_and_only_the_tail() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["restart", "web"]).success();

    let all = String::from_utf8_lossy(
        &cli.run(&wt, &["logs", "web"])
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .into_owned();
    let since = String::from_utf8_lossy(
        &cli.run(&wt, &["logs", "web", "--since-restart"])
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .into_owned();

    // Assert the relationship, not an exact line count. Every test harness here owns a
    // separate registry, so two running concurrently can be handed the same port and one
    // readiness probe can be answered by the other's server — which perturbs how many
    // startup lines land in a given log without saying anything about this behaviour.
    assert!(
        all.len() > since.len(),
        "--since-restart must drop earlier output"
    );
    assert!(
        all.ends_with(&since),
        "--since-restart must be a suffix of the whole log"
    );
    assert!(
        since.contains("Serving HTTP"),
        "and must still reach back to this run's startup: {since}"
    );

    let tail = String::from_utf8_lossy(
        &cli.run(&wt, &["logs", "web", "-n", "1"])
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .into_owned();
    assert_eq!(tail.lines().count(), 1, "{tail}");

    cli.run(&wt, &["down"]).success();
}

fn registry_of(cli: &Cli) -> grove::registry::Registry {
    grove::registry::Registry::at(cli.state.path().join("registry.json"))
}

/// Age an instance so a later command's effect on the idle clock is visible without the
/// test sleeping through it.
///
/// Both halves of the signal have to move. `up` writes a service log on the way past, so
/// an instance that only had its clock rolled back is still "busy" — correctly, and that
/// is the browser-QA protection working, but it means a test wanting a stale instance has
/// to backdate the logs too.
fn backdate(cli: &Cli, worktree: &Path, seconds: u64) {
    let entry = registry_of(cli).get(worktree).expect("get").expect("entry");

    if let Some(dir) = &entry.instance_dir {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
        for log in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let _ = std::fs::File::options()
                .write(true)
                .open(log.path())
                .map(|f| f.set_modified(when));
        }
    }

    age_clock(cli, worktree, seconds);
}

/// Move only `last_used`, leaving the service logs fresh: the shape of an instance whose
/// backend is still answering health checks long after anyone ran a grove command.
fn age_clock(cli: &Cli, worktree: &Path, seconds: u64) {
    // Edited in the file rather than through `record`, which will not move the clock
    // backwards — that invariant is what stops a command writing back a stale entry and
    // undoing its own touch, and a test wanting an aged instance has to go around it.
    let path = cli.state.path().join("registry.json");
    let mut state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("registry")).expect("json");
    state["instances"][worktree.to_str().expect("utf-8 path")]["last_used"] =
        (grove::registry::now() - seconds).into();
    std::fs::write(&path, serde_json::to_string_pretty(&state).expect("json")).expect("write");
}

fn last_used(cli: &Cli, worktree: &Path) -> Option<u64> {
    registry_of(cli)
        .get(worktree)
        .expect("get")
        .expect("entry")
        .last_used
}

/// What `--idle` sweeps is decided by this clock, so which commands advance it *is* the
/// feature. Working in an instance keeps it; looking at one must not, because agents poll
/// `status` in a loop and `ls` is what you read while deciding what to stop — either one
/// refreshing the thing it reports on would make the sweep list permanently empty.
#[test]
fn work_advances_the_idle_clock_and_inspection_leaves_it_alone() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    assert!(
        last_used(&cli, &wt).is_some(),
        "up must mark the instance used"
    );

    for inspection in [vec!["status"], vec!["ls"]] {
        backdate(&cli, &wt, 7200);
        let before = last_used(&cli, &wt);
        cli.run(&wt, &inspection).success();
        assert_eq!(
            last_used(&cli, &wt),
            before,
            "`grove {}` is a read and must not look like work",
            inspection.join(" ")
        );
    }

    for work in [vec!["run", "--", "true"], vec!["seed"], vec!["logs", "web"]] {
        backdate(&cli, &wt, 7200);
        cli.run(&wt, &work).success();
        let idle = grove::registry::now() - last_used(&cli, &wt).expect("used");
        assert!(
            idle < 60,
            "`grove {}` means someone is working here, but it read as {idle}s idle",
            work.join(" ")
        );
    }

    cli.run(&wt, &["down"]).success();
}

impl Cli {
    /// Real machine load is not something a test can arrange, so grove lets both halves
    /// be forced. Set on the child, never on this process — `set_var` is unsafe in this
    /// edition and would race the other tests sharing this binary.
    fn run_on_machine(
        &self,
        cwd: &Path,
        args: &[&str],
        load: &str,
        cores: &str,
    ) -> assert_cmd::assert::Assert {
        Command::cargo_bin("grove")
            .expect("binary")
            .current_dir(cwd)
            .env("GROVE_STATE_DIR", self.state.path())
            .env("GROVE_CACHE_DIR", self.state.path().join("store"))
            .env("PATH", self.client_path())
            .env("GROVE_PORT_RANGE", self.port_range())
            .env("GROVE_LOAD", load)
            .env("GROVE_CORES", cores)
            .args(args)
            .assert()
    }
}

/// The failure mode of this whole feature is crying wolf. An agent that learns grove
/// warns on a quiet machine learns to skip grove's warnings, including the one that
/// would have saved it an hour — so the quiet case is the case worth guarding.
#[test]
fn a_calm_machine_is_never_warned_about() {
    let cli = Cli::new();
    let a = cli.worktree("fix_login");
    let b = cli.worktree("feat_search");
    cli.run(&a, &["up"]).success();

    let out = cli.run_on_machine(&b, &["up"], "0.4", "16");
    let stderr = String::from_utf8_lossy(&out.success().get_output().stderr).into_owned();

    assert!(
        !stderr.contains("warning"),
        "two instances on an idle machine is not a pile-up: {stderr}"
    );

    cli.run(&a, &["down"]).success();
    cli.run(&b, &["down"]).success();
}

/// The other false positive: one big type-check crosses load 16 on a sixteen-core box
/// with only a couple of instances up. Nothing there is reclaimable, so the warning would
/// offer to stop an idle box that is not the problem.
#[test]
fn a_loaded_machine_with_few_instances_is_never_warned_about() {
    let cli = Cli::new();
    let a = cli.worktree("fix_login");
    let b = cli.worktree("feat_search");
    cli.run(&a, &["up"]).success();

    let out = cli.run_on_machine(&b, &["up"], "40", "8");
    let stderr = String::from_utf8_lossy(&out.success().get_output().stderr).into_owned();

    assert!(
        !stderr.contains("warning"),
        "a busy machine with nothing to reclaim is not grove's news to break: {stderr}"
    );

    cli.run(&a, &["down"]).success();
    cli.run(&b, &["down"]).success();
}

/// The pile-up forms one agent at a time, and each one is currently told nothing about
/// what it is joining. The warning has to name the boxes — "would stop 7" answers how
/// many when the question is which.
#[test]
fn joining_a_crowded_machine_warns_and_names_what_can_be_reclaimed() {
    let cli = Cli::new();
    let crowd: Vec<_> = ["one", "two", "three", "four"]
        .iter()
        .map(|s| cli.worktree(s))
        .collect();
    for wt in &crowd {
        cli.run(wt, &["up"]).success();
    }
    // Past the 2h warning window, inside the 4h default that `up` would stop it at.
    backdate(&cli, &crowd[0], 3 * 3600);

    let joining = cli.worktree("five");
    let out = cli.run_on_machine(&joining, &["up"], "30", "8");
    let stderr = String::from_utf8_lossy(&out.success().get_output().stderr).into_owned();

    assert!(stderr.contains("warning"), "{stderr}");
    assert!(stderr.contains("4 instances"), "{stderr}");
    assert!(stderr.contains("load 30"), "{stderr}");
    assert!(
        stderr.contains("one (3h)"),
        "the warning must name the stale box and its age: {stderr}"
    );
    assert!(
        stderr.contains("grove down --idle"),
        "a warning without the command that fixes it is a complaint: {stderr}"
    );

    for wt in crowd.iter().chain([&joining]) {
        cli.run(wt, &["down"]).success();
    }
}

/// A prescription that would stop nothing teaches the reader that grove's prescriptions
/// are noise.
#[test]
fn a_crowd_with_nothing_stale_is_warned_about_without_a_prescription() {
    let cli = Cli::new();
    let crowd: Vec<_> = ["one", "two", "three", "four"]
        .iter()
        .map(|s| cli.worktree(s))
        .collect();
    for wt in &crowd {
        cli.run(wt, &["up"]).success();
    }

    let joining = cli.worktree("five");
    let out = cli.run_on_machine(&joining, &["up"], "30", "8");
    let stderr = String::from_utf8_lossy(&out.success().get_output().stderr).into_owned();

    assert!(stderr.contains("warning"), "{stderr}");
    assert!(
        !stderr.contains("grove down --idle"),
        "every box is in use; there is nothing to propose: {stderr}"
    );

    for wt in crowd.iter().chain([&joining]) {
        cli.run(wt, &["down"]).success();
    }
}

/// The hours this feature exists to save went into diagnosing tests that failed because
/// the machine was buried, not because the branch was wrong. grove is in the loop for
/// `grove run`, and it knows the exit code — so failure is the one moment worth speaking
/// up, and success is the moment worth staying quiet.
#[test]
fn a_failing_run_on_a_buried_machine_says_so_and_a_passing_one_does_not() {
    let cli = Cli::new();
    let crowd: Vec<_> = ["one", "two", "three", "four"]
        .iter()
        .map(|s| cli.worktree(s))
        .collect();
    for wt in &crowd {
        cli.run(wt, &["up"]).success();
    }

    let failed = cli
        .run_on_machine(&crowd[0], &["run", "--", "false"], "30", "8")
        .failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(stderr.contains("load 30"), "{stderr}");
    assert!(
        stderr.contains("may be the machine"),
        "the note has to name the alternative explanation, or it is just trivia: {stderr}"
    );
    assert_eq!(
        failed.get_output().status.code(),
        Some(1),
        "the note must not disturb the exit code a caller is branching on"
    );

    let passed = cli
        .run_on_machine(&crowd[0], &["run", "--", "true"], "30", "8")
        .success();
    assert!(
        String::from_utf8_lossy(&passed.get_output().stderr).is_empty(),
        "a green run on a busy machine is not news"
    );

    let quiet = cli
        .run_on_machine(&crowd[0], &["run", "--", "false"], "0.2", "8")
        .failure();
    assert!(
        String::from_utf8_lossy(&quiet.get_output().stderr).is_empty(),
        "an ordinary failure on an idle machine is the branch's fault and grove should not muddy it"
    );

    for wt in &crowd {
        cli.run(wt, &["down"]).success();
    }
}

/// Eighteen rows and the stale ones scattered through them is how a pile-up goes
/// unnoticed. The instances worth reclaiming belong at the top, and the machine's state
/// belongs where someone deciding what to stop will actually read it.
#[test]
fn ls_puts_the_most_neglected_instance_first_and_reports_the_machine() {
    let cli = Cli::new();
    let fresh = cli.worktree("worked_on_lately");
    let forgotten = cli.worktree("forgotten_since_lunch");
    cli.run(&fresh, &["up"]).success();
    cli.run(&forgotten, &["up"]).success();
    backdate(&cli, &forgotten, 6 * 3600);

    let out = cli
        .run_on_machine(&fresh, &["ls"], "0.3", "16")
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    let stale = stdout.find("forgotten_since_lunch").expect("listed");
    let recent = stdout.find("worked_on_lately").expect("listed");
    assert!(
        stale < recent,
        "the reclaim candidate has to surface, not hide in the middle: {stdout}"
    );
    assert!(
        stdout.contains("6h"),
        "an idle age is what makes a row actionable: {stdout}"
    );
    assert!(
        stdout.contains("load 0.3 on 16 cores"),
        "ls is where someone deciding what to stop is already looking: {stdout}"
    );
    assert!(
        !stdout.contains("grove down --idle"),
        "a calm machine needs no prescription: {stdout}"
    );

    cli.run(&fresh, &["down"]).success();
    cli.run(&forgotten, &["down"]).success();
}

/// `pgrep | wc -l` and `uptime` got reached for before `grove ls` did. An agent should be
/// able to decide from grove directly rather than parsing a table or shelling out.
#[test]
fn ls_json_carries_what_an_agent_needs_to_decide() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    backdate(&cli, &wt, 3 * 3600);

    let out = cli
        .run_on_machine(&wt, &["ls", "--json"], "26.1", "16")
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value =
        serde_json::from_slice(&out).expect("ls --json must emit valid json");

    assert_eq!(parsed["load"], 26.1);
    assert_eq!(parsed["cores"], 16);
    assert_eq!(parsed["running"], 1);

    let instance = &parsed["instances"][0];
    assert_eq!(instance["slug"], "feat_search");
    assert_eq!(instance["running"], true);
    assert!(instance["ports"]["web"].as_u64().is_some(), "{parsed}");
    let idle = instance["idle_seconds"].as_u64().expect("idle age");
    assert!((3 * 3600..3 * 3600 + 120).contains(&idle), "{parsed}");

    cli.run(&wt, &["down"]).success();
}

#[test]
fn ls_filters_by_name_and_worktree_path() {
    let cli = Cli::new();
    let selected = cli.worktree("feat_search");
    let sibling = cli.worktree("feat_other");
    cli.run(&selected, &["up"]).success();
    cli.run(&sibling, &["up"]).success();
    let elsewhere = cli.state.path().to_path_buf();

    let by_name = cli
        .run(&elsewhere, &["ls", "feat_search"])
        .success()
        .get_output()
        .stdout
        .clone();
    let by_path = cli
        .run(
            &elsewhere,
            &["ls", "--json", "--worktree", selected.to_str().unwrap()],
        )
        .success()
        .get_output()
        .stdout
        .clone();

    let text = String::from_utf8_lossy(&by_name);
    assert!(text.contains("feat_search"), "{text}");
    assert!(!text.contains("feat_other"), "{text}");
    let parsed: serde_json::Value = serde_json::from_slice(&by_path).unwrap();
    assert_eq!(parsed["instances"].as_array().unwrap().len(), 1, "{parsed}");
    assert_eq!(parsed["instances"][0]["slug"], "feat_search");

    cli.run(&selected, &["down"]).success();
    cli.run(&sibling, &["down"]).success();
}

#[test]
fn ls_unknown_target_points_at_grove_ls() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    let err = cli
        .run(&wt, &["ls", "--worktree", "mon_nope"])
        .failure()
        .get_output()
        .stderr
        .clone();
    let err = String::from_utf8_lossy(&err);
    assert!(err.contains("no instance named `mon_nope`"), "{err}");
    assert!(err.contains("`grove ls` lists instances"), "{err}");
}

/// The point of `--idle` over `prune`: a forgotten box is one you want back tomorrow, and
/// the URL an agent wrote down has to still work when it comes back.
#[test]
fn a_swept_instance_keeps_its_ports_and_the_current_one_is_spared() {
    let cli = Cli::new();
    let here = cli.worktree("where_i_am_working");
    let stale = cli.worktree("forgotten");
    cli.run(&here, &["up"]).success();
    cli.run(&stale, &["up"]).success();

    let port_of = |wt: &Path| -> u16 {
        std::fs::read_to_string(wt.join("backend/.env.local"))
            .expect("env")
            .lines()
            .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
            .expect("API_URL")
            .parse()
            .expect("port")
    };
    let (mine, theirs) = (port_of(&here), port_of(&stale));

    backdate(&cli, &stale, 3 * 3600);
    backdate(&cli, &here, 3 * 3600);

    let out = cli.run(&here, &["down", "--idle", "2h"]).success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();

    assert!(stdout.contains("forgotten"), "{stdout}");
    assert!(
        stdout.contains("3h"),
        "naming the age is what makes the list checkable before it is acted on: {stdout}"
    );
    assert!(
        !stdout.contains("where_i_am_working"),
        "sweeping the box you are standing in is the one genuinely surprising outcome: {stdout}"
    );

    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        ureq::get(format!("http://127.0.0.1:{theirs}/"))
            .call()
            .is_err(),
        "the stale instance is still serving on {theirs}"
    );
    assert!(
        ureq::get(format!("http://127.0.0.1:{mine}/"))
            .call()
            .is_ok(),
        "the instance being worked in was stopped"
    );

    cli.run(&stale, &["up"]).success();
    assert_eq!(
        port_of(&stale),
        theirs,
        "a swept instance must come back on the ports it had, or every URL written down \
         while it ran is now wrong"
    );

    cli.run(&here, &["down"]).success();
    cli.run(&stale, &["down"]).success();
}

/// The blast radius spans other people's work, so there has to be a way to read the list
/// before committing to it.
#[test]
fn a_dry_run_names_the_casualties_without_creating_any() {
    let cli = Cli::new();
    let here = cli.worktree("where_i_am_working");
    let stale = cli.worktree("forgotten");
    cli.run(&here, &["up"]).success();
    cli.run(&stale, &["up"]).success();
    backdate(&cli, &stale, 3 * 3600);

    let out = cli
        .run(&here, &["down", "--idle", "2h", "--dry-run"])
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();

    assert!(stdout.contains("forgotten"), "{stdout}");
    assert!(stdout.contains("would stop"), "{stdout}");

    let still_up: serde_json::Value = serde_json::from_slice(
        &cli.run(&stale, &["status", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("json");
    assert_eq!(
        still_up["services"]["web"]["running"], true,
        "a dry run that stopped something is not a dry run"
    );

    cli.run(&here, &["down"]).success();
    cli.run(&stale, &["down"]).success();
}

/// Logs are not evidence of use: a backend answering health checks writes them forever,
/// which is how idle stacks stayed up for a day. The sweep goes by the last grove command.
#[test]
fn an_instance_still_writing_logs_is_swept_when_no_grove_command_ran() {
    let cli = Cli::new();
    let here = cli.worktree("where_i_am_working");
    let quiet = cli.worktree("health_check_noise");
    cli.run(&here, &["up"]).success();
    cli.run(&quiet, &["up"]).success();

    age_clock(&cli, &quiet, 3 * 3600);
    let logs = registry_of(&cli)
        .get(&quiet)
        .expect("get")
        .expect("entry")
        .instance_dir
        .expect("instance dir");
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(logs.join("web.log"))
            .expect("log")
            .write_all(b"GET /health 200\n")
            .expect("append");
    }

    let out = cli
        .run(&here, &["down", "--idle", "2h", "--dry-run"])
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();

    assert!(
        stdout.contains("would stop health_check_noise"),
        "log writes must not hide an instance nobody ran a grove command in: {stdout}"
    );

    cli.run(&here, &["down"]).success();
    cli.run(&quiet, &["down"]).success();
}

/// Dropping every swept instance's database would mean loading each worktree's config to
/// find its datastore. Refusing is better than a flag that silently does nothing.
#[test]
fn purging_a_whole_machine_is_refused_rather_than_half_done() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli.run(&wt, &["down", "--purge", "--idle", "2h"]).failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();

    assert!(
        stderr.contains("--purge"),
        "the refusal has to name the flag it is refusing: {stderr}"
    );
    assert!(
        stderr.contains("one instance") || stderr.contains("grove down --purge"),
        "and point at the form that does work: {stderr}"
    );

    cli.run(&wt, &["down"]).success();
}

/// The blunt form, for when you know you are done with everything else on the machine.
#[test]
fn all_but_this_stops_the_siblings_and_spares_the_one_you_are_in() {
    let cli = Cli::new();
    let here = cli.worktree("where_i_am_working");
    let other = cli.worktree("someone_elses");
    cli.run(&here, &["up"]).success();
    cli.run(&other, &["up"]).success();

    let out = cli.run(&here, &["down", "--all-but-this"]).success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();

    assert!(stdout.contains("someone_elses"), "{stdout}");
    assert!(!stdout.contains("where_i_am_working"), "{stdout}");

    let mine: serde_json::Value = serde_json::from_slice(
        &cli.run(&here, &["status", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("json");
    assert_eq!(
        mine["services"]["web"]["running"], true,
        "--all-but-this must mean all but this"
    );

    cli.run(&here, &["down"]).success();
}

/// A sweep that matched nothing must say so rather than printing a blank success, which
/// reads as "it worked" when in fact the window was wrong.
#[test]
fn a_sweep_that_matches_nothing_says_so() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli.run(&wt, &["down", "--idle", "9h"]).success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();

    assert!(stdout.contains("nothing to stop"), "{stdout}");

    cli.run(&wt, &["down"]).success();
}

/// A service whose readiness URL points somewhere nothing serves. The process runs
/// happily; the endpoint is dead.
const WEDGED_CONFIG: &str = r#"
version = 1

[ports]
names = ["web", "unserved"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]
API_URL = "http://localhost:{{ port.web }}"

[[service]]
name = "web"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }

# Runs forever and binds nothing. Its readiness URL points at a port no one serves, which
# is what a backend looks like once the datastore it depends on has died.
[[service]]
name = "wedged"
command = "sleep 600"
ready = { http = "http://127.0.0.1:{{ port.unserved }}/", timeout = "1s" }
"#;

/// The misdiagnosis this exists to stop. `src/llm.rs` tells agents "Grove owns application
/// readiness — run `grove status` first", and on a healthy answer sends them off to
/// `agent-browser doctor --fix`. A backend whose process is alive but whose HTTP is dead —
/// what happens when the shared datastore dies mid-suite — must not read as healthy, or
/// grove has scripted an hour of looking in the wrong place.
#[test]
fn status_separates_a_live_process_from_a_dead_endpoint() {
    let cli = Cli::with_config(WEDGED_CONFIG);
    let wt = cli.worktree("feat_search");

    // `up` fails: the wedged service never answers. That is correct, and the instance is
    // left exactly in the state this test is about — process alive, endpoint dead.
    cli.run(&wt, &["up"]).failure();

    let out = cli
        .run(&wt, &["status"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    // Scoped to the services block: port names and service names are separate namespaces
    // and both are called `web` here, which is exactly why the block is headed.
    let block = stdout
        .split_once("\nservices\n")
        .unwrap_or_else(|| panic!("status must head its service rows: {stdout}"))
        .1;
    let row = |name: &str| -> &str {
        block
            .lines()
            .find(|l| l.trim_start().starts_with(name))
            .unwrap_or_else(|| panic!("status must list {name}: {stdout}"))
    };

    let wedged = row("wedged");
    assert!(
        wedged.contains("running"),
        "the process really is alive; saying otherwise is the opposite error: {wedged}"
    );
    assert!(
        wedged.to_lowercase().contains("not answering"),
        "an alive process with a dead endpoint must not read as healthy: {wedged}"
    );

    let healthy = row("web");
    assert!(healthy.contains("answering"), "{healthy}");
    assert!(
        !healthy.to_lowercase().contains("not answering"),
        "{healthy}"
    );

    cli.run(&wt, &["down"]).success();
}

/// An unasked question is not a passed check. A service with no `ready.http` gives grove
/// nothing to probe, and reporting that as answering would launder ignorance into a
/// health claim — the exact move this whole change exists to undo.
#[test]
fn a_service_with_no_readiness_probe_is_never_called_answering() {
    let cli = Cli::with_config(
        r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[[service]]
name = "web"
command = "python3 -u -m http.server {{ port.web }}"
"#,
    );
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let parsed: serde_json::Value = serde_json::from_slice(
        &cli.run(&wt, &["status", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("json");

    assert_eq!(parsed["services"]["web"]["running"], true);
    assert_eq!(parsed["services"]["web"]["ready"], "undeclared");
    assert_eq!(parsed["services"]["web"]["url"], serde_json::Value::Null);

    cli.run(&wt, &["down"]).success();
}

/// `status --json` is what agents branch on, so the new keys have to be there and the
/// old ones have to be untouched.
#[test]
fn status_json_reports_readiness_beside_the_pid() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let parsed: serde_json::Value = serde_json::from_slice(
        &cli.run(&wt, &["status", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("json");

    let web = &parsed["services"]["web"];
    assert_eq!(web["running"], true);
    assert_eq!(web["ready"], "answering");
    assert!(
        web["url"].as_str().expect("url").starts_with("http://"),
        "a reader told 'not answering' needs the URL to try: {parsed}"
    );
    assert!(web["pid"].as_u64().is_some(), "{parsed}");
    assert_eq!(parsed["slug"], "feat_search", "existing keys must not move");

    cli.run(&wt, &["down"]).success();
}

/// A stopped service serves nothing by definition. Probing it spends the timeout to learn
/// what the pid already said, and `status` has to stay a command you run without thinking.
#[test]
fn a_stopped_service_is_reported_silent_without_being_probed() {
    let cli = Cli::with_config(WEDGED_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).failure();
    cli.run(&wt, &["down"]).success();

    let began = std::time::Instant::now();
    let parsed: serde_json::Value = serde_json::from_slice(
        &cli.run(&wt, &["status", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("json");
    let elapsed = began.elapsed();

    assert_eq!(parsed["services"]["wedged"]["running"], false);
    assert_eq!(parsed["services"]["wedged"]["ready"], "silent");
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "status on a stopped instance must not wait on probes it can answer from the pid: {elapsed:?}"
    );
}

/// The decided semantics, and the one a naive implementation gets wrong. `setup` and
/// `[[seed]]` already cover "once per worktree"; running every time is the entire reason
/// `prepare` exists. A generator that skipped a live service would leave the common loop
/// — edit the backend, `grove up` — serving stale generated code, which is the bug it was
/// added to prevent.
#[test]
fn prepare_runs_on_every_up_including_when_the_service_is_already_alive() {
    let cli = Cli::with_config(
        r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[[service]]
name = "web"
prepare = "printf 'generated\n' >> ../prepared.log"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }
"#,
    );
    let wt = cli.worktree("feat_search");
    let ran = wt.parent().expect("worktrees dir").join("prepared.log");

    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(&ran)
            .expect("prepare ran")
            .lines()
            .count(),
        1
    );

    // The service is still up. `up` starts nothing — and must still prepare.
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(&ran)
            .expect("prepare log")
            .lines()
            .count(),
        2,
        "prepare skipped a running service, so generated code would now be stale"
    );

    cli.run(&wt, &["down"]).success();
}

/// Generated code is worthless if it was generated from nothing. A frontend's generator
/// reads its own worktree's backend, so `prepare` has to run after the services declared
/// before it are answering — not merely after they were spawned.
#[test]
fn prepare_runs_after_earlier_services_are_answering() {
    let cli = Cli::with_config(
        r#"
version = 1

[ports]
names = ["backend", "frontend"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[[service]]
name = "backend"
command = "python3 -u -m http.server {{ port.backend }}"
ready = { http = "http://127.0.0.1:{{ port.backend }}/", timeout = "30s" }

# Fails outright unless the backend above is already serving.
[[service]]
name = "frontend"
prepare = "python3 -c \"import urllib.request,sys; urllib.request.urlopen('http://127.0.0.1:{{ port.backend }}/')\""
command = "python3 -u -m http.server {{ port.frontend }}"
ready = { http = "http://127.0.0.1:{{ port.frontend }}/", timeout = "30s" }
"#,
    );
    let wt = cli.worktree("feat_search");

    cli.run(&wt, &["up"]).success();

    cli.run(&wt, &["down"]).success();
}

/// A generator that failed produced nothing, or worse produced half a file. Starting the
/// service on top of that hides the cause behind whatever breaks next.
#[test]
fn a_failing_prepare_stops_up_and_shows_what_it_printed() {
    let cli = Cli::with_config(
        r#"
version = 1

[ports]
names = ["web"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[[service]]
name = "web"
prepare = "echo 'contracts generator exploded' >&2; exit 1"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }
"#,
    );
    let wt = cli.worktree("feat_search");

    let out = cli.run(&wt, &["up"]).failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();

    assert!(stderr.contains("prepare"), "{stderr}");
    assert!(
        stderr.contains("contracts generator exploded"),
        "the failure has to carry what the generator said, or it costs a round trip: {stderr}"
    );

    let parsed: serde_json::Value = serde_json::from_slice(
        &cli.run(&wt, &["status", "--json"])
            .success()
            .get_output()
            .stdout,
    )
    .expect("json");
    assert_eq!(
        parsed["services"]["web"]["running"], false,
        "the service must not start on top of a failed generator"
    );
}

/// `prune` reaches instances whose worktree — and therefore whose `.grove.toml` — is
/// gone, so the registry has to have recorded where the database lived while it still
/// could.
#[test]
fn an_instance_records_where_its_database_lives() {
    // A held listener makes the port answer, so `ensure` reuses it and the test needs no
    // Docker — the same path a developer running their own datastore takes.
    let datastore =
        std::net::TcpListener::bind("127.0.0.1:0").expect("a stand-in for the datastore");
    let port = datastore.local_addr().expect("addr").port();

    let cli = Cli::with_config(&CONFIG.replace(
        "[[service]]",
        &format!(
            r#"[[resource]]
name = "store"
kind = "docker-shared"
port = {port}
db_name = "app_{{{{ slug }}}}"

[[service]]"#
        ),
    ));
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let entry = registry_of(&cli)
        .get(&wt)
        .expect("get")
        .expect("reserved on open");
    assert_eq!(entry.db_name.as_deref(), Some("app_feat_search"));
    let resource = entry
        .db_resource
        .expect("the database's whereabouts must be recorded while the worktree exists");
    assert_eq!(resource.name, "store");
    assert_eq!(resource.port, port);

    cli.run(&wt, &["down"]).success();
}

/// The blast radius is databases, and the worktrees they belonged to are already gone —
/// so naming them before dropping anything is the whole safety story.
#[test]
fn prune_dry_run_names_orphan_databases_and_reclaims_nothing() {
    let cli = Cli::new();
    let doomed = cli.worktree("deleted_later");
    cli.run(&doomed, &["up"]).success();
    cli.run(&doomed, &["down"]).success();

    // Give it a database the config never declared, so this test does not need a datastore.
    let registry = registry_of(&cli);
    let mut entry = registry.get(&doomed).expect("get").expect("entry");
    entry.db_name = Some("app_deleted_later".to_string());
    entry.db_resource = Some(grove::registry::DbResource {
        name: "store".to_string(),
        port: 1,
    });
    registry.record(&entry).expect("record");
    std::fs::remove_dir_all(&doomed).expect("delete the worktree");

    let out = cli
        .run(&cli.fx.main, &["prune", "--dry-run"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    assert!(stdout.contains("deleted_later"), "{stdout}");
    assert!(stdout.contains("app_deleted_later"), "{stdout}");
    assert!(
        registry.get(&doomed).expect("get").is_some(),
        "a dry run that forgot the instance is not a dry run: {stdout}"
    );
}

/// Entries written before grove recorded the datastore's whereabouts cannot be reached —
/// their worktree is gone, so there is nothing left to read the port from. Saying so, and
/// handing over the command that does work, beats implying it was handled.
#[test]
fn prune_admits_which_databases_it_cannot_reach() {
    let cli = Cli::new();
    let doomed = cli.worktree("from_an_older_grove");
    cli.run(&doomed, &["up"]).success();
    cli.run(&doomed, &["down"]).success();

    let registry = registry_of(&cli);
    let mut entry = registry.get(&doomed).expect("get").expect("entry");
    entry.db_name = Some("app_from_an_older_grove".to_string());
    entry.db_resource = None; // as a v0.1.12 registry has it
    registry.record(&entry).expect("record");
    std::fs::remove_dir_all(&doomed).expect("delete the worktree");

    let out = cli
        .run(&cli.fx.main, &["prune", "--purge"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();

    assert!(stdout.contains("app_from_an_older_grove"), "{stdout}");
    assert!(
        stdout.contains("mongosh"),
        "an unreachable database should hand over the command that works: {stdout}"
    );
}

fn disk_bytes_of(cli: &Cli, worktree: &Path) -> Option<u64> {
    registry_of(cli)
        .get(worktree)
        .expect("get")
        .expect("entry")
        .disk_bytes
}

/// The dependency tree is the cost `down` never returns, and load says nothing about it.
/// `ls` is where someone deciding what to reclaim is already looking.
#[test]
fn up_records_what_setup_put_on_disk_and_ls_shows_it() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up", "--footprint"]).success();

    let bytes = disk_bytes_of(&cli, &wt).expect("measured once setup has run");
    assert!(bytes >= 2 << 20, "setup wrote 2MiB, recorded {bytes}");

    let out = cli.run(&wt, &["ls"]).success().get_output().stdout.clone();
    let listed = String::from_utf8_lossy(&out).into_owned();
    assert!(listed.contains("2.0M"), "{listed}");
    assert!(listed.contains("on disk"), "{listed}");

    let out = cli
        .run(&wt, &["ls", "--json"])
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).expect("json");
    assert_eq!(json["instances"][0]["disk_bytes"].as_u64(), Some(bytes));
    assert_eq!(json["disk_bytes"].as_u64(), Some(bytes));

    cli.run(&wt, &["down"]).success();
}

#[test]
fn up_skips_the_footprint_walk_by_default() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let wt = cli.worktree("unmeasured_setup");
    let output = cli.run(&wt, &["up"]).success().get_output().clone();
    let terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(disk_bytes_of(&cli, &wt), None);
    assert!(
        !terminal.contains("measuring dependency footprint"),
        "{terminal}"
    );
    assert!(
        !terminal.contains("still measuring dependency footprint"),
        "{terminal}"
    );
    let ls = cli.run(&wt, &["ls"]).success().get_output().stdout.clone();
    let ls = String::from_utf8_lossy(&ls);
    assert!(ls.contains("1 unmeasured (grove up --footprint)"), "{ls}");
    cli.run(&wt, &["down"]).success();
}

/// A requested walk runs even when setup was not installed during this invocation.
#[test]
fn up_footprint_measures_the_worktree_when_requested() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let wt = cli.worktree("measured_setup");
    let output = cli
        .run(&wt, &["up", "--footprint"])
        .success()
        .get_output()
        .clone();
    let terminal = String::from_utf8_lossy(&output.stderr);
    assert!(disk_bytes_of(&cli, &wt).is_some());
    assert!(
        terminal.contains("measuring dependency footprint"),
        "{terminal}"
    );
    cli.run(&wt, &["down"]).success();
}

#[test]
fn up_footprint_measures_even_when_setup_did_not_run() {
    let cli = Cli::new();
    let wt = cli.worktree("measured_without_setup");
    let output = cli
        .run(&wt, &["up", "--footprint"])
        .success()
        .get_output()
        .clone();
    let terminal = String::from_utf8_lossy(&output.stderr);
    assert!(disk_bytes_of(&cli, &wt).is_some());
    assert!(
        terminal.contains("measuring dependency footprint"),
        "{terminal}"
    );
    cli.run(&wt, &["down"]).success();
}

/// An opt-in walk refreshes a stored figure; a plain up preserves it.
#[test]
fn an_ordinary_up_does_not_walk_node_modules_again() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up", "--footprint"]).success();
    let first = disk_bytes_of(&cli, &wt).expect("measured");

    let mut blob = std::fs::OpenOptions::new()
        .append(true)
        .open(wt.join("node_modules/blob"))
        .expect("blob");
    std::io::Write::write_all(&mut blob, &vec![0u8; 2 << 20]).expect("grow");
    drop(blob);
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        disk_bytes_of(&cli, &wt),
        Some(first),
        "an ordinary up re-measured"
    );

    let dir = registry_of(&cli)
        .get(&wt)
        .expect("get")
        .expect("entry")
        .instance_dir
        .expect("instance dir");
    std::fs::remove_file(dir.join(".setup-web")).expect("forget that setup ran");
    cli.run(&wt, &["up", "--footprint"]).success();
    let again = disk_bytes_of(&cli, &wt).expect("measured");
    assert!(
        again > first,
        "setup reran but the figure stayed at {first}"
    );

    cli.run(&wt, &["down"]).success();
}

/// An orphan's directory is already gone, so its stored figure describes freed blocks.
/// Showing it would report disk the machine has already got back.
#[test]
fn ls_shows_no_size_for_an_orphan() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up", "--footprint"]).success();
    cli.run(&wt, &["down"]).success();
    std::fs::remove_dir_all(&wt).expect("delete the worktree");

    let out = cli
        .run(&cli.fx.main, &["ls"])
        .success()
        .get_output()
        .stdout
        .clone();
    let listed = String::from_utf8_lossy(&out).into_owned();
    assert!(listed.contains("orphaned"), "{listed}");
    assert!(!listed.contains("2.0M"), "{listed}");
    assert!(!listed.contains("on disk"), "{listed}");
}

/// `down` reclaims CPU and, without this line, says nothing about the gigabyte it left
/// behind — so a reader who never learns disk is separate never learns what frees it.
#[test]
fn down_says_what_it_kept_and_how_to_free_it() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up", "--footprint"]).success();

    let out = cli
        .run(&wt, &["down"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("stopped feat_search"), "{stdout}");
    assert!(stdout.contains("kept"), "{stdout}");
    assert!(stdout.contains("2.0M on disk"), "{stdout}");
    assert!(
        stdout.contains(&format!("git worktree remove {}", wt.display())),
        "{stdout}"
    );
}

#[test]
fn down_without_a_measured_size_still_names_the_disk() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    assert_eq!(disk_bytes_of(&cli, &wt), None);

    let out = cli
        .run(&wt, &["down"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("dependencies on disk"), "{stdout}");
    assert!(stdout.contains("git worktree remove"), "{stdout}");
}

/// Nothing grove put there, nothing grove should claim to have kept.
#[test]
fn down_says_nothing_about_disk_when_no_setup_ran() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(&wt, &["down"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(!stdout.contains("kept"), "{stdout}");
    assert!(!stdout.contains("on disk"), "{stdout}");
}

/// A sweep is the fleet case: whoever runs it is the one deciding whether the machine
/// has room, and "stopped, ports kept" alone reads as if it made some.
#[test]
fn a_sweep_says_how_much_disk_it_left_behind() {
    let cli = Cli::with_config(SETUP_CONFIG);
    let here = cli.worktree("feat_search");
    let stale = cli.worktree("fix_login");
    cli.run(&here, &["up", "--footprint"]).success();
    cli.run(&stale, &["up", "--footprint"]).success();
    backdate(&cli, &stale, 3 * 3600);

    let out = cli
        .run(&here, &["down", "--idle", "2h"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("stopped fix_login"), "{stdout}");
    assert!(stdout.contains("2.0M still on disk"), "{stdout}");

    cli.run(&here, &["down"]).success();
}

/// Eighteen orphans meant eighteen "left in place" lines and nothing that said
/// eighteen. The count goes in one place; the names stay, because a number nobody
/// named is a number nobody audits.
#[test]
fn prune_counts_the_databases_it_left_and_names_each_one() {
    let cli = Cli::new();
    let registry = registry_of(&cli);
    for slug in ["fix_login", "feat_search"] {
        let wt = cli.worktree(slug);
        cli.run(&wt, &["up"]).success();
        cli.run(&wt, &["down"]).success();
        let mut entry = registry.get(&wt).expect("get").expect("entry");
        entry.db_name = Some(format!("app_{slug}"));
        entry.db_resource = Some(grove::registry::DbResource {
            name: "mongo".into(),
            port: 27017,
        });
        registry.record(&entry).expect("record");
        std::fs::remove_dir_all(&wt).expect("delete the worktree");
    }

    let out = cli
        .run(&cli.fx.main, &["prune"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("app_fix_login"), "{stdout}");
    assert!(stdout.contains("app_feat_search"), "{stdout}");
    assert!(
        stdout.contains("2 databases left in place (--purge drops them)"),
        "{stdout}"
    );
    assert_eq!(stdout.matches("left in place").count(), 1, "{stdout}");
}

#[test]
fn prune_says_it_for_one_database() {
    let cli = Cli::new();
    let wt = cli.worktree("fix_login");
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["down"]).success();
    let registry = registry_of(&cli);
    let mut entry = registry.get(&wt).expect("get").expect("entry");
    entry.db_name = Some("app_fix_login".into());
    entry.db_resource = Some(grove::registry::DbResource {
        name: "mongo".into(),
        port: 27017,
    });
    registry.record(&entry).expect("record");
    std::fs::remove_dir_all(&wt).expect("delete the worktree");

    let out = cli
        .run(&cli.fx.main, &["prune"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("app_fix_login"), "{stdout}");
    assert!(
        stdout.contains("1 database left in place (--purge drops it)"),
        "{stdout}"
    );
}

/// A repo that keeps `.grove.toml` out of git leaves every new worktree without one, and
/// copying seventy-five lines by hand into each is the setup step grove exists to remove.
#[test]
fn a_worktree_without_a_config_uses_the_main_checkouts() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    std::fs::remove_file(wt.join(".grove.toml")).expect("leave the worktree without a config");

    let out = cli.run(&wt, &["up"]).success().get_output().stderr.clone();
    let stderr = String::from_utf8_lossy(&out).into_owned();
    assert!(stderr.contains("main checkout"), "{stderr}");
    assert!(stderr.contains(cli.fx.main.to_str().unwrap()), "{stderr}");

    cli.run(&wt, &["down"]).success();
}

/// Kills a stand-in server when the test ends, however it ends.
struct Squatter(std::process::Child);

impl Drop for Squatter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Something else is already serving this port when the service starts — a reservation
/// is stable across restarts, and nothing re-checks it. The service would die on bind,
/// the readiness probe would be answered by the squatter, and `up` would report success,
/// after which every request goes to whatever took the port, silently. That is the worst
/// outcome grove has, and it has to be refused before anything starts.
#[test]
fn up_refuses_when_something_else_already_answers_on_the_port() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let port: u16 = std::fs::read_to_string(wt.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");
    cli.run(&wt, &["down"]).success();

    let _squatter = Squatter(
        std::process::Command::new("python3")
            .args(["-u", "-m", "http.server", &port.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("squat the port"),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ureq::get(format!("http://127.0.0.1:{port}/"))
        .call()
        .is_err()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the squatter never answered"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let out = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
    let stderr = String::from_utf8_lossy(&out).into_owned();
    assert!(stderr.contains("already in use"), "{stderr}");
    assert!(
        stderr.contains(&port.to_string()),
        "must name the port: {stderr}"
    );
}

#[test]
fn up_allocates_inside_the_configured_port_range() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let port: u16 = std::fs::read_to_string(wt.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");
    assert!(
        cli.ports.contains(&port),
        "{port} is outside {:?}",
        cli.ports
    );
    cli.run(&wt, &["down"]).success();
}

/// Without a readiness URL there is no answer to probe, so the port check has to come
/// from the reservation itself: when none of this instance's services is running,
/// nothing should be listening on any of its ports.
#[test]
fn up_refuses_when_a_reserved_port_is_taken_and_nothing_of_its_own_is_running() {
    let config = CONFIG.replace(
        "ready = { http = \"http://127.0.0.1:{{ port.web }}/\", timeout = \"30s\" }\n",
        "",
    );
    assert!(
        !config.contains("ready"),
        "the service must declare no readiness check"
    );
    let cli = Cli::with_config(&config);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let port: u16 = std::fs::read_to_string(wt.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");
    cli.run(&wt, &["down"]).success();

    // Any listener, not only an HTTP one: a bind test is what tells.
    let _squatter = TcpListener::bind(("0.0.0.0", port)).expect("squat the port");

    let out = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
    let stderr = String::from_utf8_lossy(&out).into_owned();
    assert!(stderr.contains("already in use"), "{stderr}");
    assert!(
        stderr.contains(&port.to_string()),
        "must name the port: {stderr}"
    );
}

/// With one of its own services still running, the instance's ports cannot be told
/// apart by a bind test, so the readiness URL is what catches a squatter on the other.
#[test]
fn up_refuses_a_squatted_port_while_a_sibling_service_is_still_running() {
    let config = r#"
version = 1

[ports]
names = ["web", "api"]

[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"

[secrets.set]
API_URL = "http://localhost:{{ port.api }}"

[[service]]
name = "web"
command = "python3 -u -m http.server {{ port.web }}"
ready = { http = "http://127.0.0.1:{{ port.web }}/", timeout = "30s" }

[[service]]
name = "api"
command = "python3 -u -m http.server {{ port.api }}"
ready = { http = "http://127.0.0.1:{{ port.api }}/", timeout = "30s" }
"#;
    let cli = Cli::with_config(config);
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let port: u16 = std::fs::read_to_string(wt.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");

    // Kill only `api`, the way a crash would, so `web` keeps the instance "running".
    let pid = service_pid(&cli, &wt, "api");
    rustix::process::kill_process_group(
        rustix::process::Pid::from_raw(i32::try_from(pid).expect("pid fits i32")).expect("pid"),
        rustix::process::Signal::KILL,
    )
    .expect("kill api process group");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ureq::get(format!("http://127.0.0.1:{port}/"))
        .call()
        .is_ok()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "api never let go of {port}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let _squatter = Squatter(
        std::process::Command::new("python3")
            .args(["-u", "-m", "http.server", &port.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("squat the port"),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ureq::get(format!("http://127.0.0.1:{port}/"))
        .call()
        .is_err()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the squatter never answered"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let out = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
    let stderr = String::from_utf8_lossy(&out).into_owned();
    assert!(stderr.contains("api not started"), "{stderr}");
    assert!(stderr.contains("already answers"), "{stderr}");
}

/// Commit a lockfile in the main checkout, so worktrees created afterwards carry it.
fn with_lockfile(cli: &Cli, text: &str) {
    std::fs::write(cli.fx.main.join("package-lock.json"), text).expect("lockfile");
    common::git(&cli.fx.main, &["add", "package-lock.json"]);
    common::git(&cli.fx.main, &["commit", "-m", "lockfile"]);
}

fn installs(cli: &Cli) -> usize {
    std::fs::read_to_string(cli.fx.main.parent().unwrap().join("worktrees/installs.log"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

#[test]
fn setup_only_can_select_one_service() {
    let config = r#"
version = 1

[[service]]
name = "backend"
setup = "mkdir -p backend-env && touch backend-env/installed"

[[service]]
name = "frontend"
setup = "mkdir -p frontend-deps && touch frontend-deps/installed"
"#;
    let cli = Cli::with_config(config);
    let wt = cli.worktree("selected_setup");

    let output = cli
        .run(&wt, &["up", "--setup-only", "--service", "backend"])
        .success()
        .get_output()
        .clone();
    let terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(wt.join("backend-env/installed").exists(), "{terminal}");
    assert!(!wt.join("frontend-deps").exists(), "{terminal}");
    assert!(
        terminal.contains("setup-only: 1 services set up, 0 started"),
        "{terminal}"
    );
}

#[test]
fn up_starts_only_selected_service() {
    let config = r#"
version = 1

[[service]]
name = "backend"
command = "touch backend-started && sleep 60"

[[service]]
name = "frontend"
command = "touch frontend-started && sleep 60"
"#;
    let cli = Cli::with_config(config);
    let wt = cli.worktree("selected_start");

    cli.run(&wt, &["up", "--service", "backend"]).success();

    assert!(wt.join("backend-started").exists());
    assert!(!wt.join("frontend-started").exists());
}

#[test]
fn up_rejects_an_unknown_selected_service_with_configured_names() {
    let config = r#"
version = 1
[[service]]
name = "backend"
[[service]]
name = "frontend"
"#;
    let cli = Cli::with_config(config);
    let wt = cli.worktree("unknown_service");

    let output = cli
        .run(&wt, &["up", "--service", "nosuch", "--setup-only"])
        .failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);

    assert!(stderr.contains("nosuch"), "{stderr}");
    assert!(
        stderr.contains("backend") && stderr.contains("frontend"),
        "{stderr}"
    );
}

#[test]
fn gate_uses_only_selected_services_install_plans() {
    let config = r#"
version = 1

[[service]]
name = "backend"
setup = "mkdir -p backend-deps && touch backend-deps/installed"
[service.cache]
path = "backend-deps"
key = ["backend.lock"]

[[service]]
name = "frontend"
setup = "mkdir -p frontend-deps && touch frontend-deps/installed"
[service.cache]
path = "frontend-deps"
key = ["frontend.lock"]
"#;
    let cli = Cli::with_config(config);
    std::fs::write(cli.fx.main.join("backend.lock"), "backend-input\n").unwrap();
    std::fs::write(cli.fx.main.join("frontend.lock"), "frontend-input\n").unwrap();
    common::git(&cli.fx.main, &["add", "backend.lock", "frontend.lock"]);
    common::git(&cli.fx.main, &["commit", "-m", "add service inputs"]);

    let primed = cli.worktree("selected_gate_primed");
    cli.run(&primed, &["up", "--setup-only", "--service", "backend"])
        .success();
    let candidate = cli.worktree("selected_gate_candidate");
    let output = cli
        .run_env(
            &candidate,
            &[("GROVE_LOAD", "48"), ("GROVE_LOAD15", "52")],
            &["gate", "--service", "backend"],
        )
        .success()
        .get_output()
        .stdout
        .clone();

    assert!(
        String::from_utf8_lossy(&output).contains("load gate: link-only"),
        "{}",
        String::from_utf8_lossy(&output)
    );
}

/// The install gate holds a build at 25/35 but lets an up that only links from the store
/// through at 60/60, decided from the store key the lockfile produces, and says which.
#[test]
fn install_gate_admits_a_link_only_up_at_load_that_holds_a_full_install() {
    let cli = Cli::with_config(&format!("{CACHE_CONFIG}\n[admission]\ntimeout = \"1s\"\n"));
    with_lockfile(&cli, "lockfile A\n");
    let a = cli.worktree("gate_full");
    let b = cli.worktree("gate_link");
    let busy = [("GROVE_LOAD", "48"), ("GROVE_LOAD15", "52")];
    let text = |a: &assert_cmd::assert::Assert| {
        let out = a.get_output();
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };

    // Nothing in the store: a full install, held at load 48.
    let gate = cli.run_env(&a, &busy, &["gate"]).code(3);
    let out = text(&gate);
    assert!(
        out.contains("load gate: full install (web lockfile not in store")
            && out.contains("limits 25/35, load 48.0/52.0 over, holding"),
        "{out}"
    );
    let held = cli
        .run_env(
            &a,
            &[busy[0], busy[1], ("GROVE_HEARTBEAT_SECS", "0.05")],
            &["up", "--gate"],
        )
        .failure();
    assert!(text(&held).contains("timed out"), "{}", text(&held));
    assert!(
        text(&held).contains("over, holding: still waiting (0s of 1s)"),
        "a hold must keep saying what it waits on: {}",
        text(&held)
    );
    assert!(!text(&held).contains("grove: ready"), "{}", text(&held));
    assert_eq!(installs(&cli), 0, "a held up must not install");

    // Under the full-install limits it builds and publishes.
    let calm = [("GROVE_LOAD", "10"), ("GROVE_LOAD15", "20")];
    let up = cli.run_env(&a, &calm, &["up", "--gate"]).success();
    assert!(
        text(&up).contains("load gate: full install") && text(&up).contains("10.0/20.0 ok"),
        "{}",
        text(&up)
    );
    let stdout = String::from_utf8_lossy(&up.get_output().stdout).into_owned();
    let ready = stdout.lines().last().unwrap_or_default();
    assert!(
        ready.starts_with("grove: ready gate_full (") && ready.ends_with("s)"),
        "the last line must say the instance is ready: {stdout}"
    );
    assert_eq!(installs(&cli), 1);

    // Same lockfile in another worktree: link-only, admitted at the same load.
    let gate = cli.run_env(&b, &busy, &["gate"]).success();
    assert_eq!(
        String::from_utf8_lossy(&gate.get_output().stdout).trim(),
        "load gate: link-only (lockfile matches store), limits 60/60, load 48.0/52.0 ok"
    );
    let up = cli.run_env(&b, &busy, &["up", "--gate"]).success();
    assert!(
        text(&up).contains("load gate: link-only (lockfile matches store)"),
        "{}",
        text(&up)
    );
    assert_eq!(installs(&cli), 1, "a link-only up must not build");

    // Link-only still has a ceiling, and a 15-minute spike alone holds it.
    let gate = cli
        .run_env(
            &b,
            &[
                ("GROVE_LOAD", "40"),
                ("GROVE_LOAD15", "65"),
                ("GROVE_CORES", "16"),
            ],
            &["gate"],
        )
        .code(3);
    assert!(
        text(&gate).contains("load gate: link-only (dependencies already in place), limits 60/60, load 40.0/65.0 over"),
        "{}",
        text(&gate)
    );
    // --no-cache is always a build.
    let gate = cli.run_env(&b, &busy, &["gate", "--no-cache"]).code(3);
    assert!(
        text(&gate).contains("full install (--no-cache"),
        "{}",
        text(&gate)
    );

    cli.run(&a, &["down"]).success();
    cli.run(&b, &["down"]).success();
}

/// A 15-minute average lags a finished spike by 10 to 20 minutes, so it must not hold an
/// idle machine: once the 1-minute load is under the core count the gate admits and says
/// why. A busy 1-minute load, or one over the install limit, still holds.
#[test]
fn install_gate_admits_a_recovered_machine_whose_15_minute_load_still_lags() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let wt = cli.worktree("gate_recovered");
    let gate = |one: &str, fifteen: &str, cores: &str| {
        cli.run_env(
            &wt,
            &[
                ("GROVE_LOAD", one),
                ("GROVE_LOAD15", fifteen),
                ("GROVE_CORES", cores),
            ],
            &["gate"],
        )
    };
    let line = |a: &assert_cmd::assert::Assert| {
        String::from_utf8_lossy(&a.get_output().stdout)
            .trim()
            .to_string()
    };

    let recovered = line(&gate("2.8", "68.7", "16").success());
    assert!(
        recovered.contains("limits 25/35, load 2.8/68.7 ok (15-min still high, machine recovered: 1-min under 16 cores)"),
        "{recovered}"
    );

    let busy = line(&gate("20", "68.7", "16").code(3));
    assert!(
        busy.ends_with("load 20.0/68.7 over, holding"),
        "1-min over the core count with a high 15-min must hold: {busy}"
    );

    let over_limit = line(&gate("30", "10", "16").code(3));
    assert!(
        over_limit.ends_with("load 30.0/10.0 over, holding"),
        "1-min over the install limit must hold: {over_limit}"
    );

    let calm = line(&gate("10", "20", "4").success());
    assert!(
        calm.ends_with("load 10.0/20.0 ok"),
        "an admission the 15-min figure already allows keeps the plain wording: {calm}"
    );
    let quiet = line(&gate("2.8", "10", "16").success());
    assert!(
        quiet.ends_with("load 2.8/10.0 ok"),
        "under both limits there is nothing to explain: {quiet}"
    );
}

#[test]
fn gate_accepts_another_worktree_by_path_and_worktree_option() {
    let cli = Cli::with_config(CACHE_CONFIG);
    let target = cli.worktree("gate_target");
    let here = cli.worktree("gate_here");
    // Forced: the real load average under a parallel test run can hold a full install.
    let calm = [("GROVE_LOAD", "1"), ("GROVE_LOAD15", "1")];
    let expected = cli.run_env(&target, &calm, &["gate"]).success();
    let expected_stdout = String::from_utf8_lossy(&expected.get_output().stdout).to_string();

    for args in [
        vec!["gate", target.to_str().unwrap()],
        vec!["gate", "--worktree", target.to_str().unwrap()],
    ] {
        let actual = cli.run_env(&here, &calm, &args).success();
        assert_eq!(
            String::from_utf8_lossy(&actual.get_output().stdout),
            expected_stdout
        );
        assert_eq!(actual.get_output().status.code(), Some(0));
    }

    let busy = [("GROVE_LOAD", "48"), ("GROVE_LOAD15", "52")];
    let expected = cli.run_env(&target, &busy, &["gate"]).code(3);
    let expected_stdout = String::from_utf8_lossy(&expected.get_output().stdout).to_string();
    let actual = cli
        .run_env(
            &here,
            &busy,
            &["gate", "--worktree", target.to_str().unwrap()],
        )
        .code(3);
    assert_eq!(
        String::from_utf8_lossy(&actual.get_output().stdout),
        expected_stdout
    );
    assert_eq!(actual.get_output().status.code(), Some(3));
}

#[test]
fn gate_rejects_two_target_forms_and_reports_bad_target_paths() {
    let cli = Cli::with_config(CACHE_CONFIG);
    let cwd = cli.worktree("gate_args");
    let other = cli.worktree("other_target");

    let conflict = cli
        .run(
            &cwd,
            &[
                "gate",
                other.to_str().unwrap(),
                "--worktree",
                other.to_str().unwrap(),
            ],
        )
        .failure();
    assert!(String::from_utf8_lossy(&conflict.get_output().stderr).contains("cannot be used with"));

    let missing = cwd.parent().unwrap().join("missing-worktree");
    let missing_out = cli
        .run(&cwd, &["gate", missing.to_str().unwrap()])
        .failure();
    let missing_text = String::from_utf8_lossy(&missing_out.get_output().stderr);
    assert!(
        missing_text.contains(&format!(
            "no worktree at {}; pass an existing worktree path, or an instance name from `grove ls`",
            missing.display()
        )),
        "{missing_text}"
    );

    let not_worktree = cli.state.path().join("ordinary-directory");
    std::fs::create_dir(&not_worktree).unwrap();
    let invalid = cli
        .run(&cwd, &["gate", not_worktree.to_str().unwrap()])
        .failure();
    let invalid_text = String::from_utf8_lossy(&invalid.get_output().stderr);
    assert!(
        invalid_text.contains(&not_worktree.display().to_string()),
        "{invalid_text}"
    );
    assert!(
        invalid_text.contains("pass a git worktree path"),
        "{invalid_text}"
    );
}

#[test]
fn up_setup_only_rejects_worktree_targets() {
    let cli = Cli::with_config(CACHE_CONFIG);
    let cwd = cli.worktree("up_target_rejection");
    let target = cli.worktree("up_other");

    for args in [
        vec!["up", "--setup-only", "--dry-run", target.to_str().unwrap()],
        vec![
            "up",
            "--setup-only",
            "--dry-run",
            "--worktree",
            target.to_str().unwrap(),
        ],
    ] {
        let rejected = cli.run(&cwd, &args).failure();
        assert_eq!(rejected.get_output().status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&rejected.get_output().stderr).contains("Usage:"),
            "{}",
            String::from_utf8_lossy(&rejected.get_output().stderr)
        );
    }
}

/// `ls` reports the store from the size each entry recorded at publication and never
/// walks it: on a 10G store under load the walk kept `ls` silent for 89s.
#[test]
fn ls_reports_the_store_from_recorded_entry_sizes() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let a = cli.worktree("feat_search");
    let b = cli.worktree("fix_login");
    cli.run(&a, &["up"]).success();

    let store = cli.state.path().join("store");
    let entries: Vec<_> = std::fs::read_dir(&store)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("tree").is_dir())
        .collect();
    assert_eq!(entries.len(), 1);
    let bytes = entries[0].join("bytes");
    assert!(
        std::fs::read_to_string(&bytes)
            .unwrap()
            .trim()
            .parse::<u64>()
            .is_ok()
    );

    // A figure no walk could produce proves `ls` read the record.
    std::fs::write(&bytes, "5368709120").unwrap();
    let ls = |cli: &Cli| {
        String::from_utf8_lossy(&cli.run(&a, &["ls"]).success().get_output().stdout).into_owned()
    };
    let out = ls(&cli);
    assert!(out.contains(", store 5.0G"), "{out}");

    // An entry from before sizes were recorded is named, not walked, until up links it.
    std::fs::remove_file(&bytes).unwrap();
    let out = ls(&cli);
    assert!(
        out.contains("1 store entry unmeasured until next linked"),
        "{out}"
    );
    assert!(!out.contains(", store "), "{out}");

    cli.run(&b, &["up"]).success();
    assert!(bytes.exists(), "linking did not record the entry's size");
    let out = ls(&cli);
    assert!(out.contains(", store "), "{out}");
    assert!(!out.contains("unmeasured until"), "{out}");
}

/// A link from the store once took 197s at load 53 on the Mac with nothing printed
/// in between, and an agent reported it as hung.
#[test]
fn a_long_link_from_the_store_reports_progress() {
    let cli = Cli::with_config(&CACHE_CONFIG.replace(
        "mkdir -p node_modules &&",
        "mkdir -p node_modules && for i in $(seq 1 3000); do : > node_modules/f$i; done &&",
    ));
    with_lockfile(&cli, "lockfile A\n");
    let a = cli.worktree("first");
    let b = cli.worktree("second");
    cli.run(&a, &["up"]).success();
    let output = Command::cargo_bin("grove")
        .unwrap()
        .arg("up")
        .current_dir(&b)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env("GROVE_HEARTBEAT_SECS", "0.0002")
        .env("GROVE_MACOS_CLONE", "0")
        .assert()
        .success()
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8_lossy(&output);
    assert!(stderr.contains("linked from the store"), "{stderr}");
    let beat = stderr
        .lines()
        .find(|line| line.contains(": still linking, "))
        .unwrap_or_else(|| panic!("no heartbeat: {stderr}"));
    assert!(beat.starts_with("cache "), "{beat}");
    assert!(beat.contains(" of 3001 files ("), "{beat}");
}

/// The whole point: the second worktree on a lockfile pays nothing for its dependencies.
/// macOS clones isolate writes; other platforms share the store inode.
#[test]
fn a_second_worktree_on_the_same_lockfile_links_instead_of_installing() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let a = cli.worktree("feat_search");
    let b = cli.worktree("fix_login");

    cli.run(&a, &["up"]).success();
    assert_eq!(installs(&cli), 1);

    let out = cli.run(&b, &["up"]).success().get_output().stderr.clone();
    let stderr = String::from_utf8_lossy(&out).into_owned();
    #[cfg(not(target_os = "macos"))]
    assert!(stderr.contains("linked from the store"), "{stderr}");
    #[cfg(target_os = "macos")]
    assert!(
        stderr.contains("dependencies cloned from the store"),
        "{stderr}"
    );
    assert_eq!(installs(&cli), 1, "the second worktree ran setup again");

    use std::os::unix::fs::MetadataExt;
    let blob_a = a.join("node_modules/blob").metadata().expect("a's blob");
    let blob_b = b.join("node_modules/blob").metadata().expect("b's blob");
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(
            blob_a.ino(),
            blob_b.ino(),
            "the two worktrees hold different blocks"
        );
        assert!(
            blob_b.nlink() >= 3,
            "store + two worktrees, got nlink {}",
            blob_b.nlink()
        );
    }
    #[cfg(target_os = "macos")]
    {
        assert_ne!(blob_a.ino(), blob_b.ino());
        let original = std::fs::read(a.join("node_modules/blob")).unwrap();
        std::fs::write(b.join("node_modules/blob"), "private change").unwrap();
        assert_eq!(
            std::fs::read(a.join("node_modules/blob")).unwrap(),
            original
        );
        assert_eq!(
            a.join("node_modules/blob").metadata().unwrap().len(),
            blob_a.len()
        );
    }

    cli.run(&a, &["down"]).success();
    cli.run(&b, &["down"]).success();
}

/// A changed lockfile is simply a different key. Nobody decides anything: the worktree
/// installs once and its tree lands in the store beside the other.
#[test]
fn a_changed_lockfile_installs_again_into_its_own_entry() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let a = cli.worktree("feat_search");
    let b = cli.worktree("fix_login");
    cli.run(&a, &["up"]).success();

    std::fs::write(b.join("package-lock.json"), "lockfile B\n").expect("edit lockfile");
    let out = cli.run(&b, &["up"]).success().get_output().stderr.clone();
    let stderr = String::from_utf8_lossy(&out).into_owned();
    assert!(stderr.contains("stored as"), "{stderr}");
    assert_eq!(installs(&cli), 2);

    let entries = std::fs::read_dir(cli.state.path().join("store"))
        .expect("store")
        .count();
    assert_eq!(entries, 2, "one entry per lockfile");

    cli.run(&a, &["down"]).success();
    cli.run(&b, &["down"]).success();
}

/// `--no-cache` is the escape hatch for a store entry you distrust: it is evicted and the
/// worktree reinstalls from scratch, and what it builds becomes the entry every later
/// worktree on that lockfile links from.
#[test]
fn up_no_cache_reinstalls_and_replaces_the_store_entry() {
    use std::os::unix::fs::MetadataExt;
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let before = wt.join("node_modules/blob").metadata().expect("blob").ino();
    assert_eq!(installs(&cli), 1);
    cli.run(&wt, &["down"]).success();

    let out = cli
        .run(&wt, &["up", "--no-cache"])
        .success()
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8_lossy(&out).into_owned();
    assert!(stderr.contains("stored as"), "{stderr}");
    assert_eq!(installs(&cli), 2, "--no-cache must run setup again");

    let after = wt.join("node_modules/blob").metadata().expect("blob");
    assert_ne!(
        after.ino(),
        before,
        "the old entry's blocks are still what the worktree holds"
    );
    assert!(
        after.nlink() >= 2,
        "the fresh tree must be the new store entry, got nlink {}",
        after.nlink()
    );

    cli.run(&wt, &["down"]).success();
}

/// A store entry is only worth keeping while some registered worktree would link from
/// it. Deleting one frees nothing a worktree holds, so the only mistake possible is
/// removing an entry a stopped instance would have used on its next `up`.
#[test]
fn prune_removes_store_entries_no_worktree_references() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let kept = cli.worktree("feat_search");
    let doomed = cli.worktree("fix_login");
    cli.run(&kept, &["up"]).success();
    std::fs::write(doomed.join("package-lock.json"), "lockfile B\n").expect("edit lockfile");
    cli.run(&doomed, &["up"]).success();
    cli.run(&kept, &["down"]).success();
    cli.run(&doomed, &["down"]).success();
    let store = cli.state.path().join("store");
    assert_eq!(std::fs::read_dir(&store).expect("store").count(), 2);
    let kept_hash = registry_of(&cli)
        .get(&kept)
        .expect("get")
        .expect("entry")
        .cache_keys
        .get("web")
        .cloned()
        .expect("kept's key recorded");

    std::fs::remove_dir_all(&doomed).expect("delete the worktree");
    let out = cli
        .run(&cli.fx.main, &["prune"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("store"), "{stdout}");

    let left: Vec<String> = std::fs::read_dir(&store)
        .expect("store")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, vec![kept_hash], "{stdout}");
}

#[test]
fn prune_removes_only_old_temps_from_dead_non_grove_processes() {
    use std::process::Stdio;

    let cli = Cli::with_config(LONG_SETUP_CONFIG);
    let wt = cli.worktree("feat_search");
    use std::os::unix::process::CommandExt;

    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin!("grove"));
    command
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("PATH", cli.client_path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env_remove("GROVE_MACOS_CLONE")
        .arg("up")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.process_group(0);
    let up = command.spawn().expect("start long-running grove up");
    let up = ChildReaper(up);
    let live_pid = up.0.id();
    let store = cli.state.path().join("store");
    std::fs::create_dir_all(&store).expect("store");
    let stale_dead = store.join(format!("x.tmp-{}", dead_pid()));
    let stale_live = store.join(format!("y.tmp-{live_pid}"));
    let fresh_dead = store.join(format!("z.tmp-{}", dead_pid()));
    for path in [&stale_dead, &stale_live, &fresh_dead] {
        std::fs::create_dir_all(path).expect("temp staging dir");
        std::fs::write(path.join("payload"), "data").expect("payload");
    }
    let stale_file = store.join(format!("x-file.tmp-{}", dead_pid()));
    std::fs::write(&stale_file, "stray temp bytes").expect("temp file");
    for path in [&stale_dead, &stale_live] {
        std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(path)
            .status()
            .expect("age temp directory")
            .success()
            .then_some(())
            .expect("touch succeeded");
    }
    std::process::Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(&stale_file)
        .status()
        .expect("age temp file")
        .success()
        .then_some(())
        .expect("touch succeeded");

    let dry = cli
        .run(&cli.fx.main, &["prune", "--dry-run"])
        .success()
        .get_output()
        .stdout
        .clone();
    let dry = String::from_utf8_lossy(&dry).into_owned();
    assert!(
        dry.contains(
            &stale_dead
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string()
        ),
        "{dry}"
    );
    assert!(
        dry.contains(stale_file.file_name().unwrap().to_str().unwrap()),
        "{dry}"
    );
    assert!(
        !dry.contains(
            &stale_live
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string()
        ),
        "{dry}"
    );
    assert!(
        !dry.contains(
            &fresh_dead
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string()
        ),
        "{dry}"
    );
    assert!(stale_dead.exists() && stale_live.exists() && fresh_dead.exists());

    let real = cli
        .run(&cli.fx.main, &["prune"])
        .success()
        .get_output()
        .stdout
        .clone();
    let real = String::from_utf8_lossy(&real).into_owned();
    assert!(!stale_dead.exists(), "{real}");
    assert!(!stale_file.exists(), "{real}");
    assert!(stale_live.exists() && fresh_dead.exists(), "{real}");
}

struct ChildReaper(std::process::Child);

impl Drop for ChildReaper {
    fn drop(&mut self) {
        // The test's setup command is a child of grove; clean up its whole process group.
        unsafe {
            libc::kill(-(self.0.id() as i32), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn true");
    let pid = child.id();
    child.wait().expect("wait for true");
    pid
}

/// The memory check is the one `health` line that reads the host rather than grove's own
/// state, so the critical path is pinned through the same seam the other tests use.
#[test]
fn health_fails_on_critical_memory_pressure() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let failed = cli
        .run_env(
            &wt,
            &[
                ("GROVE_MEMORY_FREE_PCT", "18"),
                ("GROVE_SWAP_USED_PCT", "95"),
            ],
            &["health"],
        )
        .failure();
    let stdout = String::from_utf8_lossy(&failed.get_output().stdout).into_owned();
    assert!(
        stdout.contains("FAIL  memory 18% free, swap 95G of 100G used"),
        "the memory line must fail: {stdout}"
    );
    assert!(stdout.contains("memory pressure is critical"), "{stdout}");

    cli.run(&wt, &["down"]).success();
}

/// A clean machine gets a report that says so, and an exit code scripts can gate on.
#[test]
fn health_is_quiet_on_a_clean_machine() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();

    let out = cli
        .run(&wt, &["health"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(!stdout.contains("FAIL"), "{stdout}");
    assert!(stdout.contains("ok"), "{stdout}");
    assert!(stdout.contains("instances running"), "{stdout}");
    assert!(stdout.contains("store size not measured"), "{stdout}");
    assert!(
        stdout.contains("1 unmeasured (grove up --footprint)"),
        "{stdout}"
    );

    cli.run(&wt, &["down"]).success();
}

/// A slice of this test's leased ports holding exactly `blocks` ten-port blocks.
fn block_range(cli: &Cli, blocks: u16) -> String {
    format!("{}-{}", cli.ports.start, cli.ports.start + blocks * 10)
}

/// Stopped instances keep their block, so the exhaustion error must name what actually
/// releases one — not "stop instances", which frees nothing.
#[test]
fn port_block_exhaustion_names_prune_and_clean_and_prune_frees_a_block() {
    let cli = Cli::new();
    let range = block_range(&cli, 3);
    let env = [("GROVE_PORT_RANGE", range.as_str())];

    let orphaned = cli.worktree("feat_gone");
    cli.run_env(&orphaned, &env, &["up"]).success();
    cli.run_env(&orphaned, &env, &["down"]).success();
    std::fs::remove_dir_all(&orphaned).expect("remove worktree");
    let stopped = cli.worktree("feat_stopped");
    cli.run_env(&stopped, &env, &["up"]).success();
    cli.run_env(&stopped, &env, &["down"]).success();
    let running = cli.worktree("feat_running");
    cli.run_env(&running, &env, &["up"]).success();

    let late = cli.worktree("feat_late");
    let failed = cli.run_env(&late, &env, &["up"]).failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(stderr.contains("no free port block"), "{stderr}");
    assert!(
        stderr.contains("3 blocks, 3 held by grove (1 running, 1 stopped, 1 orphaned)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("no stopped instance has been idle long enough"),
        "{stderr}"
    );
    assert!(stderr.contains("grove release --stopped"), "{stderr}");
    assert!(stderr.contains("grove prune"), "{stderr}");
    assert!(stderr.contains("grove clean"), "{stderr}");
    assert!(stderr.contains("GROVE_PORT_RANGE"), "{stderr}");
    assert!(!stderr.contains("stop instances"), "{stderr}");

    cli.run_env(&running, &env, &["prune"]).success();
    cli.run_env(&late, &env, &["up"]).success();

    cli.run_env(&late, &env, &["down"]).success();
    cli.run_env(&running, &env, &["down"]).success();
}

fn web_port(cli: &Cli, worktree: &Path) -> Option<u16> {
    registry_of(cli)
        .get(worktree)
        .expect("get")
        .expect("entry")
        .ports
        .get("web")
        .copied()
}

fn ls_row(cli: &Cli, cwd: &Path, slug: &str) -> String {
    let out = cli.run(cwd, &["ls"]).success().get_output().stdout.clone();
    String::from_utf8_lossy(&out)
        .lines()
        .find(|line| line.starts_with(&format!("{slug} ")))
        .unwrap_or_else(|| panic!("no ls row for {slug}"))
        .to_string()
}

/// An exhausted range with stopped instances idle past an hour is not exhausted: `up`
/// takes the block of the one idle longest, says so, and leaves the fresher one alone.
#[test]
fn exhausted_up_takes_the_block_of_the_longest_idle_stopped_instance() {
    let cli = Cli::new();
    let range = block_range(&cli, 3);
    let env = [("GROVE_PORT_RANGE", range.as_str())];

    let mut blocks = Vec::new();
    for (slug, idle) in [
        ("feat_old", 3 * 3600),
        ("feat_older", 9 * 3600),
        ("feat_fresh", 60),
    ] {
        let wt = cli.worktree(slug);
        cli.run_env(&wt, &env, &["up"]).success();
        cli.run_env(&wt, &env, &["down"]).success();
        age_clock(&cli, &wt, idle);
        blocks.push((wt.clone(), web_port(&cli, &wt).expect("port")));
    }
    let (older, older_port) = blocks[1].clone();

    let late = cli.worktree("feat_late");
    let up = cli.run_env(&late, &env, &["up"]).success();
    let stderr = String::from_utf8_lossy(&up.get_output().stderr).into_owned();
    assert!(
        stderr.contains("from stopped feat_older (idle 9h)"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("no free port block").count(), 1, "{stderr}");
    assert_eq!(web_port(&cli, &late), Some(older_port));
    assert_eq!(web_port(&cli, &older), None);
    assert_eq!(web_port(&cli, &blocks[0].0), Some(blocks[0].1));
    assert_eq!(web_port(&cli, &blocks[2].0), Some(blocks[2].1));
    assert!(
        ls_row(&cli, &late, "feat_older").contains("stopped (no ports)"),
        "{}",
        ls_row(&cli, &late, "feat_older")
    );

    cli.run_env(&late, &env, &["down"]).success();
}

/// `release` without `--yes` names what it would free and frees nothing.
#[test]
fn release_dry_run_changes_nothing() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_idle");
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["down"]).success();
    age_clock(&cli, &wt, 2 * 3600);
    let port = web_port(&cli, &wt).expect("port");
    let before = std::fs::read_to_string(cli.state.path().join("registry.json")).expect("read");

    let out = cli
        .run(&wt, &["release", "--stopped"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("would release feat_idle"), "{stdout}");
    assert!(stdout.contains(&format!("web={port}")), "{stdout}");
    assert!(stdout.contains("Nothing released (dry run)"), "{stdout}");

    let after = std::fs::read_to_string(cli.state.path().join("registry.json")).expect("read");
    assert_eq!(before, after);
    assert!(ls_row(&cli, &wt, "feat_idle").contains("stopped "));
    assert!(!ls_row(&cli, &wt, "feat_idle").contains("no ports"));
}

/// `release --stopped --yes` frees the blocks of stopped instances idle past --min-age,
/// skips younger and running ones, keeps the worktree and its env files, and `ls` shows
/// what happened.
#[test]
fn release_yes_frees_stopped_blocks_and_ls_reflects_it() {
    let cli = Cli::new();
    let idle = cli.worktree("feat_idle");
    cli.run(&idle, &["up"]).success();
    cli.run(&idle, &["down"]).success();
    age_clock(&cli, &idle, 2 * 3600);
    let young = cli.worktree("feat_young");
    cli.run(&young, &["up"]).success();
    cli.run(&young, &["down"]).success();
    let running = cli.worktree("feat_running");
    cli.run(&running, &["up"]).success();
    age_clock(&cli, &running, 5 * 3600);
    let env_file = idle.join("backend/.env.local");
    let rendered = std::fs::read_to_string(&env_file).expect("env");

    let out = cli
        .run(&idle, &["release", "--stopped", "--yes"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("released feat_idle"), "{stdout}");
    assert!(!stdout.contains("feat_young"), "{stdout}");
    assert!(!stdout.contains("feat_running"), "{stdout}");

    assert_eq!(web_port(&cli, &idle), None);
    assert!(web_port(&cli, &young).is_some());
    assert!(web_port(&cli, &running).is_some());
    assert_eq!(std::fs::read_to_string(&env_file).expect("env"), rendered);
    assert!(ls_row(&cli, &idle, "feat_idle").contains("stopped (no ports)"));
    assert!(!ls_row(&cli, &idle, "feat_young").contains("no ports"));

    let json = cli
        .run(&idle, &["ls", "--json"])
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&json).expect("json");
    let row = json["instances"]
        .as_array()
        .expect("instances")
        .iter()
        .find(|i| i["slug"] == "feat_idle")
        .expect("row")
        .clone();
    assert_eq!(row["released"], true);

    cli.run(&running, &["down"]).success();
}

/// Naming a running instance is refused before anything is released.
#[test]
fn release_refuses_a_running_instance() {
    let cli = Cli::new();
    let stopped = cli.worktree("feat_stopped");
    cli.run(&stopped, &["up"]).success();
    cli.run(&stopped, &["down"]).success();
    let running = cli.worktree("feat_running");
    cli.run(&running, &["up"]).success();

    let failed = cli
        .run(
            &running,
            &["release", "feat_stopped", "feat_running", "--yes"],
        )
        .failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(stderr.contains("feat_running is running"), "{stderr}");
    assert!(stderr.contains("grove down feat_running"), "{stderr}");
    assert!(web_port(&cli, &running).is_some());
    assert!(web_port(&cli, &stopped).is_some());

    cli.run(&running, &["down"]).success();
}

/// A released instance comes back on a block allocated afresh, with its env rendered for
/// the new port, even when another instance has since taken its old one.
#[test]
fn released_instance_up_gets_a_new_block() {
    let cli = Cli::new();
    let range = block_range(&cli, 2);
    let env = [("GROVE_PORT_RANGE", range.as_str())];

    let first = cli.worktree("feat_first");
    cli.run_env(&first, &env, &["up"]).success();
    cli.run_env(&first, &env, &["down"]).success();
    cli.run_env(&first, &env, &["release", "feat_first", "--yes"])
        .success();
    assert_eq!(web_port(&cli, &first), None);

    // Another instance may now take the old block, so the comeback must allocate anew.
    let second = cli.worktree("feat_second");
    cli.run_env(&second, &env, &["up"]).success();
    let second_port = web_port(&cli, &second).expect("port");

    cli.run_env(&first, &env, &["up"]).success();
    let new = web_port(&cli, &first).expect("new port");
    assert_ne!(new, second_port);
    let rendered = std::fs::read_to_string(first.join("backend/.env.local")).expect("env");
    assert!(
        rendered.contains(&format!("http://localhost:{new}")),
        "{rendered}"
    );
    assert!(!ls_row(&cli, &first, "feat_first").contains("no ports"));

    cli.run_env(&first, &env, &["down"]).success();
    cli.run_env(&second, &env, &["down"]).success();
}

/// Reserved blocks count whether or not anything is listening: a stopped instance holds
/// its block exactly as a running one does.
#[test]
fn health_reports_port_block_pressure_at_its_thresholds() {
    let cli = Cli::new();
    let range = block_range(&cli, 5);
    let env = [("GROVE_PORT_RANGE", range.as_str())];
    let reserve = |slug: &str| {
        let wt = cli.worktree(slug);
        cli.run_env(&wt, &env, &["status"]);
        wt
    };
    let health = |wt: &Path| {
        let out = cli.run_env(wt, &env, &["health"]).get_output().clone();
        let line = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim_start)
            .find(|l| l.contains("port blocks"))
            .unwrap_or_default()
            .to_string();
        (out.status.success(), line)
    };

    let first = reserve("feat_a");
    let (ok, line) = health(&first);
    assert!(ok, "{line}");
    assert!(line.starts_with("ok"), "{line}");
    assert!(line.contains("1 of 5 port blocks reserved (20%)"), "{line}");

    for slug in ["feat_b", "feat_c", "feat_d"] {
        reserve(slug);
    }
    let (ok, line) = health(&first);
    assert!(ok, "a warning alone must not fail health: {line}");
    assert!(line.starts_with("warn"), "{line}");
    assert!(line.contains("4 of 5 port blocks reserved (80%)"), "{line}");
    assert!(line.contains("grove clean"), "{line}");
    assert!(line.contains("grove prune"), "{line}");

    reserve("feat_e");
    let (ok, line) = health(&first);
    assert!(!ok, "a full range must fail health");
    assert!(line.starts_with("FAIL"), "{line}");
    assert!(
        line.contains("5 of 5 port blocks reserved (100%)"),
        "{line}"
    );
    let out = cli.run_env(&first, &env, &["health"]).get_output().clone();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("grove prune"), "{stdout}");
    assert!(stdout.contains("grove clean"), "{stdout}");
}

#[test]
fn health_reports_the_pane_that_started_a_running_instance() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run_env(&wt, &[("HERDR_PANE_ID", "wT:pX")], &["up"])
        .success();

    let output = cli
        .run(&wt, &["health"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&output);
    assert!(
        stdout.contains("feat_search running, started by herdr pane wT:pX"),
        "{stdout}"
    );
    cli.run(&wt, &["down"]).success();
}

/// The case the command exists for: something is listening on a grove port and no
/// instance is running there — a `down` that missed a child, a server from an older
/// grove, a squatter. Health names it and hands over the command that ends it.
#[test]
fn health_names_a_listener_no_instance_owns() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    let port: u16 = std::fs::read_to_string(wt.join("backend/.env.local"))
        .expect("env")
        .lines()
        .find_map(|l| l.strip_prefix("API_URL=http://localhost:"))
        .expect("API_URL")
        .parse()
        .expect("port");
    cli.run(&wt, &["down"]).success();

    let _squatter = Squatter(
        std::process::Command::new("python3")
            .args(["-u", "-m", "http.server", &port.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("squat the port"),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ureq::get(format!("http://127.0.0.1:{port}/"))
        .call()
        .is_err()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the squatter never answered"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let out = cli
        .run(&wt, &["health"])
        .failure()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("FAIL"), "{stdout}");
    assert!(stdout.contains(&format!("port {port}")), "{stdout}");
    assert!(
        stdout.contains("feat_search"),
        "must say who reserved it: {stdout}"
    );
    assert!(stdout.contains("kill"), "must hand over the fix: {stdout}");
}

#[test]
fn health_flags_orphans_and_points_at_prune() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["down"]).success();
    std::fs::remove_dir_all(&wt).expect("delete the worktree");

    let out = cli
        .run(&cli.fx.main, &["health"])
        .failure()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(stdout.contains("FAIL"), "{stdout}");
    assert!(stdout.contains("orphan"), "{stdout}");
    assert!(stdout.contains("grove prune"), "{stdout}");
}

#[test]
fn health_json_lists_every_finding_with_its_fix() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["down"]).success();
    std::fs::remove_dir_all(&wt).expect("delete the worktree");

    let out = cli
        .run(&cli.fx.main, &["health", "--json"])
        .failure()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).expect("json");
    let findings = json.as_array().expect("an array of findings");
    let orphan = findings
        .iter()
        .find(|f| f["level"] == "fail" && f["what"].as_str().unwrap_or("").contains("orphan"))
        .expect("the orphan finding");
    assert!(
        orphan["fix"].as_str().unwrap_or("").contains("grove prune"),
        "{json}"
    );
    assert!(findings.iter().any(|f| f["level"] == "ok"), "{json}");
}

/// The shared datastore listens inside grove's range on every machine, and it is nobody's
/// stray. The registry records where each instance's database lives, which is enough to
/// tell it from a server a `down` missed.
#[test]
fn health_does_not_mistake_a_recorded_datastore_for_a_stray_listener() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["down"]).success();

    let port = cli.ports.start + 90;
    let _datastore = TcpListener::bind(("127.0.0.1", port)).expect("stand in for mongo");
    let registry = registry_of(&cli);
    let mut entry = registry.get(&wt).expect("get").expect("entry");
    entry.db_name = Some("app_feat_search".into());
    entry.db_resource = Some(grove::registry::DbResource {
        name: "mongo".into(),
        port,
    });
    registry.record(&entry).expect("record");

    let out = cli
        .run(&wt, &["health"])
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out).into_owned();
    assert!(!stdout.contains("FAIL"), "{stdout}");
    assert!(
        stdout.contains("mongo"),
        "should name the datastore it recognised: {stdout}"
    );
}

fn stderr_of(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

/// An instance nobody has touched past the repo's window is stopped by the next `up`,
/// whoever runs it. The pile-up forms one agent at a time, and `up` is the one moment the
/// agent adding to it is present.
#[test]
fn up_stops_sibling_instances_idle_past_the_repos_window() {
    let config = CONFIG.replace("[ports]", "[idle]\nstop_after = \"1h\"\n\n[ports]");
    let cli = Cli::with_config(&config);
    let stale = cli.worktree("fix_login");
    let fresh = cli.worktree("feat_search");
    cli.run(&stale, &["up"]).success();
    backdate(&cli, &stale, 3 * 3600);

    let out = cli.run(&fresh, &["up"]).success();
    assert!(
        stderr_of(&out).contains("grove: stopped idle fix_login (no grove command for 3h)"),
        "{}",
        stderr_of(&out)
    );

    let entry = registry_of(&cli).get(&stale).expect("get").expect("entry");
    assert!(!entry.is_running(), "the stale instance is still running");
    assert!(!entry.ports.is_empty(), "its ports must stay reserved");

    cli.run(&fresh, &["down"]).success();
}

/// A repo with no `[idle]` section still gets swept, at four hours.
#[test]
fn up_stops_siblings_after_four_hours_when_the_repo_declares_no_window() {
    let cli = Cli::new();
    let stale = cli.worktree("fix_login");
    let recent = cli.worktree("fix_signup");
    let fresh = cli.worktree("feat_search");
    cli.run(&stale, &["up"]).success();
    cli.run(&recent, &["up"]).success();
    backdate(&cli, &stale, 5 * 3600);
    backdate(&cli, &recent, 3 * 3600);

    let out = cli.run(&fresh, &["up"]).success();
    assert!(
        stderr_of(&out).contains("grove: stopped idle fix_login (no grove command for 5h)"),
        "{}",
        stderr_of(&out)
    );
    assert!(!registry_of(&cli).get(&stale).unwrap().unwrap().is_running());
    assert!(
        registry_of(&cli)
            .get(&recent)
            .unwrap()
            .unwrap()
            .is_running(),
        "three hours is inside the default window"
    );

    cli.run(&recent, &["down"]).success();
    cli.run(&fresh, &["down"]).success();
}

/// The regression behind nine stacks idling for 11-22h: services that keep logging made
/// every instance look used. Only the last grove command counts.
#[test]
fn an_instance_with_fresh_logs_but_an_old_grove_command_is_stopped() {
    let cli = Cli::new();
    let stale = cli.worktree("fix_login");
    let fresh = cli.worktree("feat_search");
    cli.run(&stale, &["up"]).success();
    age_clock(&cli, &stale, 6 * 3600);

    let ls = cli.run(&fresh, &["ls"]).success();
    let stdout = String::from_utf8_lossy(&ls.get_output().stdout).into_owned();
    let row = stdout
        .lines()
        .find(|l| l.starts_with("fix_login"))
        .expect("row");
    assert!(row.contains("idle 6h"), "{row}");

    cli.run(&fresh, &["up"]).success();
    assert!(!registry_of(&cli).get(&stale).unwrap().unwrap().is_running());

    cli.run(&fresh, &["down"]).success();
}

/// `run` is what an agent does most, so it has to sweep too.
#[test]
fn run_stops_stale_siblings_and_leaves_the_current_and_fresh_instances_alone() {
    let cli = Cli::new();
    let stale = cli.worktree("fix_login");
    let busy = cli.worktree("fix_signup");
    let here = cli.worktree("feat_search");
    for wt in [&stale, &busy, &here] {
        cli.run(wt, &["up"]).success();
    }
    backdate(&cli, &stale, 5 * 3600);
    backdate(&cli, &here, 5 * 3600);

    let out = cli.run(&here, &["run", "--", "true"]).success();
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("grove: stopped idle fix_login (no grove command for 5h)"),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("stopped idle").count(),
        1,
        "only the stale sibling should be named: {stderr}"
    );
    assert!(!registry_of(&cli).get(&stale).unwrap().unwrap().is_running());
    assert!(registry_of(&cli).get(&busy).unwrap().unwrap().is_running());
    assert!(
        registry_of(&cli).get(&here).unwrap().unwrap().is_running(),
        "the instance the command runs in must never be stopped"
    );

    cli.run(&busy, &["down"]).success();
    cli.run(&here, &["down"]).success();
}

/// An `up` held at the load gate has already started. If its idle clock only moved after
/// the gate opened, a sibling's `up` or `run` during a ten-minute wait would stop the
/// services under it, and the `up` would then start them again on top of the wreckage.
#[test]
fn an_up_held_at_the_gate_is_not_stopped_by_a_sibling_sweep() {
    use std::io::BufRead;
    let cli = Cli::with_config(&format!("{CACHE_CONFIG}\n[admission]\ntimeout = \"60s\"\n"));
    with_lockfile(&cli, "lockfile A\n");
    let waiting = cli.worktree("gate_waiting");
    let sibling = cli.worktree("gate_sibling");
    cli.run_env(
        &waiting,
        &[("GROVE_LOAD", "1"), ("GROVE_LOAD15", "1")],
        &["up", "--gate"],
    )
    .success();
    age_clock(&cli, &waiting, 6 * 3600);

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .args(["up", "--gate"])
        .current_dir(&waiting)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("PATH", cli.client_path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env("GROVE_HEARTBEAT_SECS", "0.1")
        .env("GROVE_LOAD", "70")
        .env("GROVE_LOAD15", "70")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn up");
    let stderr = child.stderr.take().unwrap();
    let (lines, received) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            let _ = lines.send(line);
        }
    });
    let mut seen = Vec::new();
    loop {
        let line = received
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("the gate never reported holding: {seen:?}"));
        let holding = line.contains("still waiting");
        seen.push(line);
        if holding {
            break;
        }
    }

    let idle = grove::registry::now() - last_used(&cli, &waiting).expect("used");
    assert!(
        idle < 60,
        "an up that is already waiting is working here, but it read as {idle}s idle"
    );
    cli.run(&sibling, &["run", "--", "true"]).success();
    assert!(
        child.try_wait().unwrap().is_none(),
        "the gated up exited early: {seen:?}"
    );
    assert!(
        registry_of(&cli)
            .get(&waiting)
            .unwrap()
            .unwrap()
            .is_running(),
        "a sibling's sweep stopped an instance whose up was waiting at the gate"
    );

    child.kill().expect("kill the held up");
    child.wait().expect("reap");
    reader.join().unwrap();
    cli.run(&waiting, &["down"]).success();
}

/// `up` has the same protection: the instance being started is not its own sibling.
#[test]
fn up_never_stops_the_instance_it_is_running_in() {
    let cli = Cli::new();
    let here = cli.worktree("feat_search");
    cli.run(&here, &["up"]).success();
    backdate(&cli, &here, 9 * 3600);

    let out = cli.run(&here, &["up"]).success();
    assert!(
        !stderr_of(&out).contains("stopped idle"),
        "{}",
        stderr_of(&out)
    );
    assert!(registry_of(&cli).get(&here).unwrap().unwrap().is_running());

    cli.run(&here, &["down"]).success();
}

/// `stop_after = "off"` is the opt-out; the old warning-only behaviour.
#[test]
fn off_disables_stopping_idle_siblings() {
    let config = CONFIG.replace("[ports]", "[idle]\nstop_after = \"off\"\n\n[ports]");
    let cli = Cli::with_config(&config);
    let stale = cli.worktree("fix_login");
    let fresh = cli.worktree("feat_search");
    cli.run(&stale, &["up"]).success();
    backdate(&cli, &stale, 9 * 3600);

    cli.run(&fresh, &["up"]).success();
    cli.run(&fresh, &["run", "--", "true"]).success();
    assert!(
        registry_of(&cli).get(&stale).unwrap().unwrap().is_running(),
        "`off` must leave siblings running"
    );

    cli.run(&stale, &["down"]).success();
    cli.run(&fresh, &["down"]).success();
}

/// Memory is the number this machine ran out of on 2026-09-10 while load and disk looked
/// survivable. Health reports it from the gauge that separates a healthy machine from a
/// dying one: swap, not free pages.
#[test]
fn health_reports_memory_and_swap() {
    let cli = Cli::new();
    let wt = cli.worktree("feat_search");
    let out = cli
        .run(&wt, &["health", "--json"])
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).expect("json");
    let memory = json
        .as_array()
        .expect("array")
        .iter()
        .find(|f| f["what"].as_str().unwrap_or("").contains("swap"))
        .expect("a finding about memory and swap");
    assert!(memory["what"].as_str().unwrap().contains("free"), "{json}");
}

#[test]
fn an_existing_worktree_switches_to_the_cached_changed_lockfile() {
    let config = CACHE_CONFIG.replace(
        "head -c 1048576 /dev/zero > node_modules/blob",
        "cp package-lock.json node_modules/blob",
    );
    let cli = Cli::with_config(&config);
    with_lockfile(&cli, "version A\n");
    let existing = cli.worktree("existing");
    let seed = cli.worktree("seed");
    cli.run(&existing, &["up"]).success();
    std::fs::write(seed.join("package-lock.json"), "version B\n").expect("lockfile");
    cli.run(&seed, &["up"]).success();
    std::fs::write(existing.join("package-lock.json"), "version B\n").expect("lockfile");
    cli.run(&existing, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(existing.join("node_modules/blob")).unwrap(),
        "version B\n"
    );
    assert_eq!(
        installs(&cli),
        2,
        "reuse the warm entry instead of installing again"
    );
}

#[test]
fn a_failed_store_link_keeps_the_existing_dependencies() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let existing = cli.worktree("existing");
    cli.run(&existing, &["up"]).success();
    let entry = registry_of(&cli).get(&existing).unwrap().unwrap();
    let hash = &entry.cache_keys["web"];
    let tree = grove::store::entry(&cli.state.path().join("store"), hash);
    std::fs::remove_dir_all(&tree).expect("remove fixture store");
    std::fs::write(&tree, "invalid tree").expect("corrupt fixture store");
    std::fs::remove_file(entry.instance_dir.unwrap().join(".setup-web")).expect("forget setup");
    cli.run(&existing, &["up"]).failure();
    assert!(
        existing.join("node_modules/blob").exists(),
        "failed refresh destroyed the old install"
    );
}

#[test]
fn a_truncated_store_does_not_produce_a_successful_install() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let seed = cli.worktree("seed");
    let fresh = cli.worktree("fresh");
    cli.run(&seed, &["up"]).success();
    let entry = registry_of(&cli).get(&seed).unwrap().unwrap();
    let tree = grove::store::entry(&cli.state.path().join("store"), &entry.cache_keys["web"]);
    std::fs::remove_file(tree.join("blob")).expect("truncate store");
    let output = cli
        .run(&fresh, &["up"])
        .failure()
        .get_output()
        .stderr
        .clone();
    assert!(String::from_utf8_lossy(&output).contains("incomplete"));
    let state = registry_of(&cli).get(&fresh).unwrap().unwrap();
    assert!(!state.instance_dir.unwrap().join(".setup-web").exists());
    assert!(!fresh.join("node_modules").exists());
}

#[test]
fn a_failed_reinstall_restores_the_previous_install() {
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "lockfile A\n");
    let wt = cli.worktree("existing");
    cli.run(&wt, &["up"]).success();
    let failing = CACHE_CONFIG.replace(
        "mkdir -p node_modules &&",
        "exit 1; mkdir -p node_modules &&",
    );
    std::fs::write(wt.join(".grove.toml"), failing).unwrap();
    cli.run(&wt, &["up"]).failure();
    assert!(wt.join("node_modules/blob").exists());
}

#[test]
fn simultaneous_worktrees_install_one_shared_entry() {
    let cli = Cli::with_config(&CACHE_CONFIG.replace(
        "mkdir -p node_modules &&",
        "sleep 1; mkdir -p node_modules &&",
    ));
    with_lockfile(&cli, "lockfile A\n");
    let worktrees = [
        cli.worktree("first"),
        cli.worktree("second"),
        cli.worktree("third"),
    ];
    let mut children = Vec::new();
    for wt in &worktrees {
        children.push(
            std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
                .arg("up")
                .current_dir(wt)
                .env("GROVE_STATE_DIR", cli.state.path())
                .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
                .env("GROVE_PORT_RANGE", cli.port_range())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("start up"),
        );
    }
    for child in children {
        let output = child.wait_with_output().expect("wait up");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        installs(&cli),
        1,
        "concurrent cache misses must share one install"
    );
    for wt in worktrees {
        assert!(wt.join("node_modules/blob").exists());
    }
}

#[test]
fn a_warm_nested_cache_creates_the_missing_parent_directory() {
    let config = CACHE_CONFIG.replace("node_modules", "build/deps");
    let cli = Cli::with_config(&config);
    with_lockfile(&cli, "lockfile A\n");
    let seed = cli.worktree("seed");
    let fresh = cli.worktree("fresh");
    cli.run(&seed, &["up"]).success();
    assert!(!fresh.join("build").exists());
    cli.run(&fresh, &["up"]).success();
    assert!(fresh.join("build/deps/blob").exists());
    assert_eq!(installs(&cli), 1);
}

#[test]
fn setup_cannot_publish_a_tree_under_changed_cache_inputs() {
    let config = CACHE_CONFIG.replace(
        "mkdir -p node_modules &&",
        "echo changed > package-lock.json; mkdir -p node_modules &&",
    );
    let cli = Cli::with_config(&config);
    with_lockfile(&cli, "lockfile A\n");
    let wt = cli.worktree("changed");
    let output = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
    assert!(String::from_utf8_lossy(&output).contains("setup changed its cache key files"));
    let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
    assert!(!entry.instance_dir.unwrap().join(".setup-web").exists());
    assert!(!wt.join("node_modules").exists());
    assert!(!cli.state.path().join("store").exists());
}

#[test]
fn a_frontend_setup_failure_after_backend_setup_names_the_failed_step() {
    let config = CACHE_CONFIG.replace("name = \"web\"", "name = \"frontend\"").replace(
        "[[service]]",
        "[[service]]\nname = \"backend\"\nsetup = \"touch backend-ready\"\ncommand = \"sleep 60\"\n\n[[service]]",
    );
    let cli = Cli::with_config(&config);
    let wt = cli.worktree("missing_lockfile");
    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    assert!(wt.join("backend-ready").exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("frontend: dependency setup failed"));
}

#[test]
fn every_configured_setup_reports_completion_before_up_succeeds() {
    let config = CACHE_CONFIG.replace("name = \"web\"", "name = \"frontend\"").replace(
        "[[service]]",
        "[[service]]\nname = \"backend\"\nsetup = \"touch backend-ready\"\ncommand = \"sleep 60\"\n\n[[service]]",
    );
    let cli = Cli::with_config(&config);
    with_lockfile(&cli, "lockfile A\n");
    let wt = cli.worktree("complete");
    cli.run(&wt, &["up"]).success();
    let output = cli
        .run(&wt, &["up", "--footprint"])
        .success()
        .get_output()
        .clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("backend: dependency setup complete"),
        "{stderr}"
    );
    assert!(
        stderr.contains("frontend: dependency setup complete"),
        "{stderr}"
    );
    assert!(wt.join("backend-ready").exists());
    assert!(wt.join("node_modules/blob").exists());
}

fn phase_seconds(stderr: &str, phase: &str, outcome: &str) -> f64 {
    let prefix = format!("timing: {phase}: {outcome} (");
    let value = stderr
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)
                .and_then(|value| value.strip_suffix("s)"))
        })
        .unwrap_or_else(|| panic!("missing {prefix} in {stderr}"));
    let seconds: f64 = value.parse().expect("duration in seconds");
    assert!(seconds.is_finite() && seconds >= 0.0);
    seconds
}

#[test]
fn phase_durations_distinguish_warm_link_work_from_setup_and_seeds() {
    let config = format!("{CACHE_CONFIG}\n[[seed]]\nname = \"demo\"\ncommand = \"sleep 0.1\"\n");
    let config = config.replace("[[service]]", "[[service]]\nprepare = \"sleep 0.1\"");
    let cli = Cli::with_config(&config);
    with_lockfile(&cli, "timing fixture\n");
    let seed = cli.worktree("seed");
    cli.run(&seed, &["up"]).success();
    let wt = cli.worktree("warm");
    std::fs::create_dir(wt.join("node_modules")).unwrap();
    std::fs::write(wt.join("node_modules/old"), "old install").unwrap();
    let output = cli
        .run(&wt, &["up", "--footprint"])
        .success()
        .get_output()
        .clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    for phase in [
        "web: setup lock wait",
        "web: shared cache lock wait",
        "web: dependency setup",
        "web: dependency replacement",
        "web: old install cleanup",
        "dependency footprint",
        "web: process start",
        "web: readiness",
    ] {
        phase_seconds(&stderr, phase, "ok");
    }
    let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
    let hash = &entry.cache_keys["web"];
    for phase in ["inventory read", "tree creation", "inventory validation"] {
        phase_seconds(&stderr, &format!("cache {hash}: {phase}"), "ok");
    }
    assert!(phase_seconds(&stderr, "seed demo", "ok") >= 0.1);
    assert!(phase_seconds(&stderr, "web: prepare", "ok") >= 0.1);
    assert_eq!(installs(&cli), 1);
    assert!(!wt.join("node_modules/old").exists());
    assert!(wt.join("node_modules/blob").exists());
    let output = cli.run(&wt, &["up"]).success().get_output().clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("timing: seed demo:"),
        "a skipped seed must not report execution time"
    );
    assert!(!stderr.contains("tree creation:"));
}

#[test]
fn phase_durations_report_failed_seeds_without_changing_the_exit_status() {
    let cli = Cli::with_config(&format!(
        "{CONFIG}\n[[seed]]\nname = \"broken\"\ncommand = \"sleep 0.1; echo seed-tail-marker; exit 7\"\n"
    ));
    let wt = cli.worktree("broken");
    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(phase_seconds(&stderr, "seed broken", "failed") >= 0.1);
    assert!(stderr.contains("seed broken failed"));
    let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
    let log = entry.instance_dir.unwrap().join("seed-broken.log");
    assert!(stderr.contains(&format!("full output in {}", log.display())));
    assert!(!stderr.contains("seed-tail-marker"));
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("seed-tail-marker")
    );
    assert!(!stderr.contains("timing: web: process start:"));
}

#[test]
fn backup_cleanup_failure_warns_without_failing_a_completed_install() {
    use std::os::unix::fs::PermissionsExt;

    for warm in [false, true] {
        let cli = Cli::with_config(CACHE_CONFIG);
        with_lockfile(&cli, "cleanup fixture\n");
        if warm {
            let seed = cli.worktree("seed");
            cli.run(&seed, &["up"]).success();
        }
        let wt = cli.worktree("old_install");
        let protected = wt.join("node_modules/protected");
        std::fs::create_dir_all(&protected).unwrap();
        std::fs::write(protected.join("old"), "old install").unwrap();
        // A deterministic filesystem error, without a concurrent writer's timing race.
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o555)).unwrap();
        let output = cli.run(&wt, &["up"]).get_output().clone();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let backup = std::path::PathBuf::from(
            stderr
                .lines()
                .find_map(|line| {
                    line.split_once("backup retained at ")
                        .and_then(|(_, path)| {
                            path.strip_suffix(". The new dependencies are ready.")
                        })
                })
                .expect("failed cleanup retains the backup"),
        );
        // Restore permissions before assertions so fixture cleanup also works on failure.
        std::fs::set_permissions(
            backup.join("protected"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "warm={warm}: {stderr}");
        assert!(
            stderr.contains("warning: web: old install cleanup failed"),
            "{stderr}"
        );
        assert!(stderr.contains(backup.to_str().unwrap()), "{stderr}");
        phase_seconds(&stderr, "web: old install cleanup", "failed");
        assert!(backup.join("protected/old").exists());
        common::git(&wt, &["add", "-A"]);
        let staged = common::git(&wt, &["diff", "--cached", "--name-only"]);
        assert!(
            !staged.contains("protected/old"),
            "retained dependencies must stay out of Git: {staged}"
        );

        assert!(wt.join("node_modules/blob").exists());
        assert!(service_pid(&cli, &wt, "web") > 0);
        let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
        assert!(entry.instance_dir.unwrap().join(".setup-web").exists());
        let retry = cli.run(&wt, &["up"]).success().get_output().clone();
        assert!(!String::from_utf8_lossy(&retry.stderr).contains("tree creation"));
        assert_eq!(installs(&cli), 1);
    }
}

// Pin a directory descriptor like a watcher with in-flight cache operations. The
// writer records whether its original tree still existed when TERM arrived.
fn writer_fixture() -> Cli {
    let config = CACHE_CONFIG.replace(
        "mkdir -p node_modules && head -c 1048576 /dev/zero > node_modules/blob && echo installed >> ../installs.log",
        "python3 setup.py",
    ).replace("python3 -u -m http.server {{ port.web }}", "exec python3 writer.py {{ port.web }}");
    let cli = Cli::with_config(&config);
    with_lockfile(&cli, "old");
    std::fs::write(
        cli.fx.main.join("setup.py"),
        r#"
from pathlib import Path
import time
assert not Path('writer.running').exists(), 'live writer during install'
Path('node_modules/.vite').mkdir(parents=True)
Path('node_modules/version').write_text(Path('package-lock.json').read_text())
if Path('fail-install').exists():
    raise RuntimeError('deliberate install failure')
"#,
    )
    .unwrap();
    std::fs::write(cli.fx.main.join("writer.py"), r#"
import http.server, os, signal, sys, threading, time
from pathlib import Path
root = Path.cwd()
version = Path('node_modules/version').read_text()
fd = os.open('node_modules/.vite', os.O_RDONLY)
Path('writer.running').write_text(str(os.getpid()))
def stop(*args):
    with open(root / 'stops', 'a') as log:
        log.write(version + ':' + str((root / 'node_modules/version').read_text() == version) + '\n')
    (root / 'writer.running').unlink(missing_ok=True)
    os._exit(0)
signal.signal(signal.SIGTERM, stop)
def write():
    while True:
        f = os.open('writer', os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600, dir_fd=fd)
        os.write(f, version.encode())
        os.close(f)
        time.sleep(0.005)
threading.Thread(target=write, daemon=True).start()
Path('served-version').write_text(version)
http.server.HTTPServer(('127.0.0.1', int(sys.argv[1])), http.server.SimpleHTTPRequestHandler).serve_forever()
"#).unwrap();
    common::git(&cli.fx.main, &["add", "setup.py", "writer.py"]);
    common::git(&cli.fx.main, &["commit", "-m", "add dependency writer"]);
    cli
}

#[test]
fn dependency_refresh_stops_real_writer_before_swap_and_restarts_on_new_tree() {
    for warm in [false, true] {
        let cli = writer_fixture();
        let wt = cli.worktree("writer");
        cli.run(&wt, &["up"]).success();
        let old = service_pid(&cli, &wt, "web");
        cli.run(&wt, &["up"]).success();
        assert_eq!(
            service_pid(&cli, &wt, "web"),
            old,
            "unchanged setup must keep its process"
        );
        if warm {
            let prime = cli.worktree("prime");
            std::fs::write(prime.join("package-lock.json"), "new").unwrap();
            cli.run(&prime, &["up"]).success();
        }
        std::fs::write(wt.join("package-lock.json"), "new").unwrap();
        cli.run(&wt, &["up"]).success();
        assert_ne!(service_pid(&cli, &wt, "web"), old);
        assert_eq!(
            std::fs::read_to_string(wt.join("stops")).unwrap(),
            "old:True\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("served-version")).unwrap(),
            "new"
        );
    }
}

#[test]
fn dependency_refresh_failure_restores_tree_and_recovers_real_writer() {
    let cli = writer_fixture();
    let wt = cli.worktree("recover");
    cli.run(&wt, &["up"]).success();
    let old = service_pid(&cli, &wt, "web");
    std::fs::write(wt.join("package-lock.json"), "new").unwrap();
    std::fs::write(wt.join("fail-install"), "").unwrap();
    cli.run(&wt, &["up"]).failure();
    assert_ne!(
        service_pid(&cli, &wt, "web"),
        old,
        "the recovered writer needs a new process"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("node_modules/version")).unwrap(),
        "old"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("stops")).unwrap(),
        "old:True\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("served-version")).unwrap(),
        "old"
    );
}

fn spawn_start(cli: &Cli, wt: &Path, command: &str) -> std::process::Child {
    std::process::Command::new(assert_cmd::cargo::cargo_bin!("grove"))
        .current_dir(wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env_remove("GROVE_MACOS_CLONE")
        .arg(command)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn concurrent_up_waits_through_prepare_and_reuses_the_started_service() {
    for command in ["up", "restart"] {
        let config = CACHE_CONFIG.replace(
            "[[service]]",
            "[[service]]\nprepare = \"python3 prepare.py\"",
        );
        let cli = Cli::with_config(&config);
        with_lockfile(&cli, "concurrent");
        std::fs::write(
            cli.fx.main.join("prepare.py"),
            r#"
from pathlib import Path
import time
with open('entered', 'a') as f:
    f.write('prepare\n')
end = time.monotonic() + 15
while not Path('release').exists() and time.monotonic() < end:
    time.sleep(0.01)
assert Path('release').exists(), 'test never released prepare'
"#,
        )
        .unwrap();
        common::git(&cli.fx.main, &["add", "prepare.py"]);
        common::git(&cli.fx.main, &["commit", "-m", "add gated prepare"]);
        let wt = cli.worktree("concurrent");
        let first = spawn_start(&cli, &wt, "up");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !wt.join("entered").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let second = spawn_start(&cli, &wt, command);
        std::thread::sleep(std::time::Duration::from_secs(1));
        let entries = std::fs::read_to_string(wt.join("entered")).unwrap();
        std::fs::write(wt.join("release"), "").unwrap();
        let first = first.wait_with_output().unwrap();
        let second = second.wait_with_output().unwrap();
        assert_eq!(
            entries, "prepare\n",
            "second up must wait for the whole first up"
        );
        assert!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert!(
            second.status.success(),
            "{}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(service_pid(&cli, &wt, "web") > 0);
    }
}

fn up_with_clone(cli: &Cli, wt: &Path) -> std::process::Output {
    Command::cargo_bin("grove")
        .unwrap()
        .current_dir(wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env("GROVE_MACOS_CLONE", "1")
        .arg("up")
        .output()
        .unwrap()
}

#[cfg(target_os = "macos")]
#[test]
fn clone_trial_isolates_writes_and_preserves_links_modes_and_replacement() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let config = CACHE_CONFIG.replace(
        "echo installed >> ../installs.log",
        "ln -s blob node_modules/tool && chmod 755 node_modules/blob && echo installed >> ../installs.log",
    );
    let cli = Cli::with_config(&config);
    with_lockfile(&cli, "clone fixture\n");
    let seed = cli.worktree("seed");
    cli.run(&seed, &["up"]).success();
    let wt = cli.worktree("clone");
    for replacement in [false, true] {
        if replacement {
            let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
            std::fs::remove_file(entry.instance_dir.unwrap().join(".setup-web")).unwrap();
            std::fs::write(wt.join("node_modules/obsolete"), "old").unwrap();
        }
        let output = up_with_clone(&cli, &wt);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            stderr.contains("dependencies cloned from the store"),
            "{stderr}"
        );
        let original = seed.join("node_modules/blob");
        let copy = wt.join("node_modules/blob");
        assert_ne!(
            original.metadata().unwrap().ino(),
            copy.metadata().unwrap().ino()
        );
        assert_eq!(copy.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(
            std::fs::read_link(wt.join("node_modules/tool")).unwrap(),
            Path::new("blob")
        );
        assert_eq!(
            std::fs::read(&copy).unwrap(),
            std::fs::read(&original).unwrap()
        );
        std::fs::write(&copy, "private change").unwrap();
        assert_eq!(original.metadata().unwrap().len(), 1048576);
        assert!(!wt.join("node_modules/obsolete").exists());
    }
    let normal = cli.worktree("default");
    cli.run(&normal, &["up"]).success();
    assert_ne!(
        seed.join("node_modules/blob").metadata().unwrap().ino(),
        normal.join("node_modules/blob").metadata().unwrap().ino()
    );
    let hardlinked = cli.worktree("opt_out");
    let output = Command::cargo_bin("grove")
        .unwrap()
        .current_dir(&hardlinked)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env("GROVE_MACOS_CLONE", "0")
        .arg("up")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("linked from the store"), "{stderr}");
    assert_eq!(
        seed.join("node_modules/blob").metadata().unwrap().ino(),
        hardlinked
            .join("node_modules/blob")
            .metadata()
            .unwrap()
            .ino()
    );
    assert_eq!(installs(&cli), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn clone_trial_rejects_invalid_stores_before_replacing_the_old_install() {
    for corruption in ["incomplete", "not a directory"] {
        let cli = Cli::with_config(CACHE_CONFIG);
        with_lockfile(&cli, "clone fixture\n");
        let seed = cli.worktree("seed");
        cli.run(&seed, &["up"]).success();
        let entry = registry_of(&cli).get(&seed).unwrap().unwrap();
        let tree = grove::store::entry(&cli.state.path().join("store"), &entry.cache_keys["web"]);
        if corruption == "incomplete" {
            std::fs::remove_file(tree.join("blob")).unwrap();
        } else {
            let original = tree.with_file_name("original");
            std::fs::rename(&tree, &original).unwrap();
            std::os::unix::fs::symlink(&original, &tree).unwrap();
        }
        let wt = cli.worktree("old_install");
        std::fs::create_dir(wt.join("node_modules")).unwrap();
        std::fs::write(wt.join("node_modules/old"), "keep me").unwrap();
        let output = up_with_clone(&cli, &wt);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(corruption), "{stderr}");
        assert_eq!(
            std::fs::read_to_string(wt.join("node_modules/old")).unwrap(),
            "keep me"
        );
        let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
        assert!(!entry.instance_dir.unwrap().join(".setup-web").exists());
        assert!(!std::fs::read_dir(&wt).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".node_modules.grove-stage-")
        }));
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn clone_trial_flag_keeps_hardlinks_on_linux() {
    use std::os::unix::fs::MetadataExt;
    let cli = Cli::with_config(CACHE_CONFIG);
    with_lockfile(&cli, "clone fixture\n");
    let seed = cli.worktree("seed");
    cli.run(&seed, &["up"]).success();
    let wt = cli.worktree("linux");
    let output = up_with_clone(&cli, &wt);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        seed.join("node_modules/blob").metadata().unwrap().ino(),
        wt.join("node_modules/blob").metadata().unwrap().ino()
    );
}

const INPUT_SETUP_CONFIG: &str = r#"
version = 1
[ports]
names = ["web"]
[[service]]
name = "web"
cwd = "backend"
setup = "echo installed >> installs; test ! -f fail && if test -f mutate; then echo changed >> uv.lock; fi"
setup_inputs = ["uv.lock", "pyproject.toml"]
command = "sleep 60"
"#;

fn input_setup_worktree(cli: &Cli) -> std::path::PathBuf {
    let wt = cli.worktree("inputs");
    std::fs::create_dir_all(wt.join("backend")).unwrap();
    for file in ["uv.lock", "pyproject.toml"] {
        std::fs::write(wt.join("backend").join(file), "initial").unwrap();
    }
    wt
}

fn input_setup_runs(wt: &Path) -> usize {
    std::fs::read_to_string(wt.join("backend/installs"))
        .unwrap()
        .lines()
        .count()
}

fn input_setup_with_venv_config() -> String {
    INPUT_SETUP_CONFIG.replace(
        "echo installed >> installs",
        "mkdir -p .venv/bin; touch .venv/pyvenv.cfg; printf '#!/bin/sh\\nexit 0\\n' > .venv/bin/python; chmod +x .venv/bin/python; echo installed >> installs",
    )
}

#[test]
fn setup_receipt_checks_uv_lock_before_skipping() {
    use std::os::unix::fs::PermissionsExt;
    for drifted in [false, true] {
        let cli = Cli::with_config(&input_setup_with_venv_config());
        let wt = input_setup_worktree(&cli);
        cli.run(&wt, &["up", "--setup-only"]).success();
        assert_eq!(input_setup_runs(&wt), 1);
        let uv = cli.state.path().join("uv");
        std::fs::write(
            &uv,
            format!(
                "#!/bin/sh\nfrozen=0\ncheck=0\nfor arg in \"$@\"; do\ncase \"$arg\" in --frozen) frozen=1;; --check) check=1;; esac\ndone\nif [ \"$frozen$check\" = 11 ]; then echo checked >> uv-checks; exit {}; fi\nexit 0\n",
                i32::from(drifted)
            ),
        )
        .unwrap();
        std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = cli
            .run(&wt, &["up", "--setup-only"])
            .success()
            .get_output()
            .clone();
        assert_eq!(input_setup_runs(&wt), if drifted { 2 } else { 1 });
        assert_eq!(
            String::from_utf8_lossy(&output.stderr)
                .contains("web: .venv does not match uv.lock; rerunning setup"),
            drifted
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("backend/uv-checks")).unwrap(),
            "checked\n"
        );
    }
}

#[test]
fn cached_setup_checks_uv_lock_before_skipping() {
    use std::os::unix::fs::PermissionsExt;
    let config = input_setup_with_venv_config()
        .replace("setup_inputs = [\"uv.lock\", \"pyproject.toml\"]", "")
        + "\n[service.cache]\npath = \".venv\"\nkey = [\"uv.lock\"]\n";
    let cli = Cli::with_config(&config);
    let wt = input_setup_worktree(&cli);
    cli.run(&wt, &["up", "--setup-only"]).success();
    let uv = cli.state.path().join("uv");
    for drifted in [false, true] {
        std::fs::write(
            &uv,
            format!(
                "#!/bin/sh\n[ \"$*\" = 'sync --frozen --check' ] || exit 2\necho checked >> uv-checks\nexit {}\n",
                i32::from(drifted)
            ),
        )
        .unwrap();
        std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = cli
            .run(&wt, &["up", "--setup-only"])
            .success()
            .get_output()
            .clone();
        assert_eq!(
            String::from_utf8_lossy(&output.stderr)
                .contains("web: .venv does not match uv.lock; rerunning setup"),
            drifted
        );
    }
    assert_eq!(
        std::fs::read_to_string(wt.join("backend/uv-checks")).unwrap(),
        "checked\nchecked\n"
    );
}

#[test]
fn setup_receipt_still_skips_when_uv_is_not_on_path() {
    let cli = Cli::with_config(&input_setup_with_venv_config());
    let wt = input_setup_worktree(&cli);
    cli.run(&wt, &["up", "--setup-only"]).success();
    let empty_path = tempfile::tempdir().unwrap();
    let mut command = Command::cargo_bin("grove").expect("binary");
    let output = command
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", empty_path.path().display()),
        )
        .args(["up", "--setup-only"])
        .assert()
        .success()
        .get_output()
        .clone();
    assert_eq!(input_setup_runs(&wt), 1);
    assert!(!String::from_utf8_lossy(&output.stderr).contains(".venv does not match uv.lock"));
}

#[test]
fn uncached_setup_output_explains_the_grove_dependency_cache() {
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    for (args, expected) in [
        (
            vec!["up", "--setup-only", "--dry-run"],
            "web: will run setup (no grove dependency cache)",
        ),
        (
            vec!["up", "--setup-only"],
            "web: ran setup (no grove dependency cache)",
        ),
    ] {
        let output = cli.run(&wt, &args).success().get_output().clone();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains("no cache declared"), "{text}");
    }
}

#[test]
fn setup_inputs_rerun_only_when_declared_inputs_or_command_change() {
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 1);
    for (i, file) in ["uv.lock", "pyproject.toml"].iter().enumerate() {
        std::fs::write(wt.join("backend").join(file), "changed").unwrap();
        cli.run(&wt, &["up"]).success();
        assert_eq!(input_setup_runs(&wt), i + 2);
    }
    std::fs::write(
        wt.join(".grove.toml"),
        INPUT_SETUP_CONFIG.replace("echo installed", "echo updated"),
    )
    .unwrap();
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 4);
    std::fs::rename(wt.join("backend/uv.lock"), wt.join("backend/renamed.lock")).unwrap();
    let config = std::fs::read_to_string(wt.join(".grove.toml")).unwrap();
    std::fs::write(
        wt.join(".grove.toml"),
        config.replace(
            "setup_inputs = [\"uv.lock\"",
            "setup_inputs = [\"renamed.lock\"",
        ),
    )
    .unwrap();
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 5);
    cli.run(&wt, &["up", "--no-cache"]).success();
    assert_eq!(input_setup_runs(&wt), 6);
    assert!(!cli.state.path().join("store").exists());
}

/// A repo with dependencies and nothing to serve (Pulumi, tooling) still needs `up` to
/// give each worktree its install, without inventing a process to supervise.
#[test]
fn a_setup_only_service_installs_dependencies_and_starts_nothing() {
    let cli = Cli::with_config(
        "version = 1\n[[service]]\nname = \"venv\"\nsetup = \"echo installed >> installs\"\n\
         setup_inputs = [\"uv.lock\"]\n",
    );
    let wt = cli.worktree("infra");
    std::fs::write(wt.join("uv.lock"), "initial").unwrap();

    cli.run(&wt, &["doctor"]).success();
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(wt.join("installs")).unwrap(),
        "installed\n"
    );
    std::fs::write(wt.join("uv.lock"), "changed").unwrap();
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(wt.join("installs"))
            .unwrap()
            .lines()
            .count(),
        2,
        "a changed input reruns setup"
    );

    let out = cli
        .run(&wt, &["status"])
        .success()
        .get_output()
        .stdout
        .clone();
    let status = String::from_utf8_lossy(&out);
    assert!(
        !status.contains("stopped"),
        "nothing to run is not a stopped service: {status}"
    );
}

#[test]
fn setup_inputs_migrate_a_command_only_marker_once() {
    let legacy = INPUT_SETUP_CONFIG.replace("setup_inputs = [\"uv.lock\", \"pyproject.toml\"]", "");
    let cli = Cli::with_config(&legacy);
    let wt = input_setup_worktree(&cli);
    cli.run(&wt, &["up"]).success();
    std::fs::write(wt.join(".grove.toml"), INPUT_SETUP_CONFIG).unwrap();
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 2);
}

#[test]
fn setup_inputs_missing_or_unreadable_files_do_not_reuse_a_marker() {
    for unreadable in [false, true] {
        let cli = Cli::with_config(INPUT_SETUP_CONFIG);
        let wt = input_setup_worktree(&cli);
        cli.run(&wt, &["up"]).success();
        let input = wt.join("backend/uv.lock");
        std::fs::remove_file(&input).unwrap();
        if unreadable {
            std::fs::create_dir(&input).unwrap();
        }
        let output = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
        let error = String::from_utf8_lossy(&output);
        assert!(
            error.contains("web") && error.contains("uv.lock"),
            "{error}"
        );
        assert_eq!(input_setup_runs(&wt), 1);
    }
}

#[test]
fn setup_inputs_failed_setup_is_retried() {
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    cli.run(&wt, &["up"]).success();
    std::fs::write(wt.join("backend/uv.lock"), "changed").unwrap();
    std::fs::write(wt.join("backend/fail"), "").unwrap();
    cli.run(&wt, &["up"]).failure();
    std::fs::remove_file(wt.join("backend/fail")).unwrap();
    std::fs::write(wt.join("backend/uv.lock"), "initial").unwrap();
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 3);
}

#[test]
fn setup_inputs_changed_during_setup_do_not_get_a_success_marker() {
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    std::fs::write(wt.join("backend/mutate"), "").unwrap();
    let output = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
    assert!(String::from_utf8_lossy(&output).contains("setup changed its setup_inputs"));
    std::fs::remove_file(wt.join("backend/mutate")).unwrap();
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 2);
}

#[test]
fn doctor_warns_when_setup_cannot_notice_changed_dependency_files() {
    for (declaration, warned) in [
        ("", true),
        ("setup_inputs = ['uv.lock']", false),
        ("cache = {path = 'deps', key = ['uv.lock']}", false),
    ] {
        let config = format!(
            "version = 1\n[ports]\nnames = ['web']\n[[service]]\nname = 'web'\nsetup = 'echo setup'\ncommand = 'sleep 60'\n{declaration}\n"
        );
        let cli = Cli::with_config(&config);
        let wt = cli.worktree("lint");
        let output = cli
            .run(&wt, &["doctor"])
            .success()
            .get_output()
            .stdout
            .clone();
        assert_eq!(
            String::from_utf8_lossy(&output).contains("web: setup tracks only its command"),
            warned
        );
    }
}

#[test]
fn doctor_rejects_a_readiness_probe_without_an_explicit_timeout() {
    let cli = Cli::with_config(&CONFIG.replace(", timeout = \"30s\"", ""));
    let wt = cli.worktree("missing_timeout");
    let output = cli
        .run(&wt, &["doctor"])
        .failure()
        .get_output()
        .stderr
        .clone();
    assert!(String::from_utf8_lossy(&output).contains("missing field `timeout`"));
}

#[test]
fn readiness_timeout_names_the_log_and_observes_tcp_acceptance() {
    for (command, accepted) in [
        ("sleep 60", false),
        (
            "python3 -u -c 'import socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind((\"127.0.0.1\",{{ port.web }})); s.listen(128); print(\"listening without HTTP\"); time.sleep(60)'",
            true,
        ),
    ] {
        let config = format!(
            "version = 1\n[ports]\nnames = ['web']\n[[service]]\nname = 'web'\ncommand = '''{command}'''\nready = {{http = 'http://localhost:{{{{ port.web }}}}/', timeout = '2s'}}\n"
        );
        let cli = Cli::with_config(&config);
        let wt = cli.worktree("timeout");
        let output = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
        let error = String::from_utf8_lossy(&output);
        let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
        let log = entry.instance_dir.unwrap().join("web.log");
        assert!(
            error.contains(&format!("full output in {}", log.display())),
            "{error}"
        );
        let expected = if accepted {
            "TCP check: accepted"
        } else {
            "TCP check: refused"
        };
        assert!(error.contains(expected), "{error}");
    }
}

/// mact-run's `end` once removed a worktree while its `grove up` was still waiting on
/// the backend; the backend then died on a missing setting and grove reported only that.
#[test]
fn readiness_failure_says_when_the_worktree_was_removed_during_up() {
    let config = r#"version = 1
[ports]
names = ['web']
[[service]]
name = 'web'
command = '''sleep 1; rm -rf "$PWD"; exit 1'''
ready = {http = 'http://localhost:{{ port.web }}/', timeout = '10s'}
"#;
    let cli = Cli::with_config(config);
    let wt = cli.worktree("vanishing");
    let output = cli.run(&wt, &["up"]).failure().get_output().stderr.clone();
    let error = String::from_utf8_lossy(&output);
    assert!(!wt.exists());
    assert!(
        error.contains("web exited before answering on http://localhost:")
            && error.contains(&format!(
                "the worktree {} no longer exists: something removed it while grove up was running",
                wt.display()
            )),
        "{error}"
    );
}

fn saved_up_log(output: &std::process::Output) -> std::path::PathBuf {
    let stderr = String::from_utf8_lossy(&output.stderr);
    std::path::PathBuf::from(
        stderr
            .lines()
            .last()
            .unwrap()
            .strip_prefix("up log: ")
            .expect("last line names run log"),
    )
}

#[test]
fn up_logs_preserve_both_streams_errors_exit_codes_and_prior_runs() {
    use std::os::unix::fs::PermissionsExt;
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    let first = cli.run(&wt, &["up"]).success().get_output().clone();
    let path = saved_up_log(&first);
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(
        body.contains("timing: web: dependency setup: ok") && body.contains("instance  inputs"),
        "{body}"
    );
    assert!(body.contains("grove up exit code: 0"), "{body}");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::write(wt.join("backend/fail"), "").unwrap();
    let failed = cli
        .run(&wt, &["up", "--no-cache"])
        .failure()
        .get_output()
        .clone();
    let failed_path = saved_up_log(&failed);
    let failed_body = std::fs::read_to_string(&failed_path).unwrap();
    assert!(
        failed_body.contains("dependency setup failed"),
        "{failed_body}"
    );
    assert!(
        failed_body.contains("grove up exit code: 1"),
        "{failed_body}"
    );
    assert_ne!(path, failed_path);
    assert_eq!(std::fs::read_to_string(path).unwrap(), body);
}

#[test]
fn up_logs_preserve_config_errors_before_instance_open() {
    let cli = Cli::with_config(&CONFIG.replace(", timeout = \"30s\"", ""));
    let wt = cli.worktree("bad_config");
    let failed = cli.run(&wt, &["up"]).failure().get_output().clone();
    let body = std::fs::read_to_string(saved_up_log(&failed)).unwrap();
    assert!(
        body.contains("missing field `timeout`") && body.contains("grove up exit code: 1"),
        "{body}"
    );
}

#[test]
fn up_logs_finish_when_a_downstream_reader_closes_early() {
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .arg("up")
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = std::fs::read_to_string(saved_up_log(&output)).unwrap();
    assert!(
        body.contains("instance  inputs") && body.contains("grove up exit code: 0"),
        "{body}"
    );
}

#[test]
fn up_logs_accept_the_argument_terminator() {
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    cli.run(&wt, &["up", "--"]).success();
}

#[test]
fn up_logs_cancel_the_worker_before_it_can_start_services() {
    let config = INPUT_SETUP_CONFIG.replace(
        "echo installed >> installs; test ! -f fail && if test -f mutate; then echo changed >> uv.lock; fi",
        "touch started; sleep 3; touch finished",
    );
    let cli = Cli::with_config(&config);
    let wt = input_setup_worktree(&cli);
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .arg("up")
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !wt.join("backend/started").exists() {
        assert!(std::time::Instant::now() < deadline, "setup did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // SAFETY: child.id() is the live process this test owns.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(143));
    // A signal to one PID, as before logging existed, does not recursively cancel
    // setup subprocesses. The Grove worker must not start services after they finish.
    std::thread::sleep(std::time::Duration::from_millis(3200));
    assert!(
        registry_of(&cli)
            .get(&wt)
            .unwrap()
            .unwrap()
            .services
            .is_empty()
    );
    let body = std::fs::read_to_string(saved_up_log(&output)).unwrap();
    assert!(body.contains("grove up exit code: 143"), "{body}");
}

#[test]
fn up_logs_keep_the_newest_fifty_without_deleting_active_or_unrelated_files() {
    let cli = Cli::with_config(INPUT_SETUP_CONFIG);
    let wt = input_setup_worktree(&cli);
    let output = cli.run(&wt, &["up"]).success().get_output().clone();
    let log = saved_up_log(&output);
    let dir = log.parent().unwrap();
    for number in 1..=60 {
        std::fs::write(dir.join(format!("{number}-123.log")), "old run").unwrap();
    }
    std::fs::write(dir.join("notes.log"), "keep").unwrap();
    let active = std::fs::File::create(dir.join("0-123.log")).unwrap();
    active.lock().unwrap();
    cli.run(&wt, &["up"]).success();
    assert!(!dir.join("12-123.log").exists());
    assert!(dir.join("13-123.log").exists());
    assert!(
        dir.join("0-123.log").exists(),
        "active log must survive rotation"
    );
    assert!(dir.join("notes.log").exists());
    assert_eq!(
        std::fs::read_dir(dir).unwrap().count(),
        52,
        "50 recent, one active, one unrelated"
    );
    drop(active);
    cli.run(&wt, &["up"]).success();
    assert!(!dir.join("0-123.log").exists());
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 51);
}

#[test]
fn heavy_run_admission_controls_child_start_and_preserves_its_exit_code() {
    let cases = [
        (true, "1", "", 7, true),
        (true, "4", "", 1, false),
        (true, "8", "", 1, false),
        (true, "8", "max_load = 9\n", 7, true),
        (false, "8", "", 7, true),
        (true, "NaN", "", 1, false),
    ];
    for (heavy, load, threshold, code, started) in cases {
        let cli = Cli::with_config(&format!(
            "{CONFIG}\n[admission]\n{threshold}timeout = \"50ms\"\n"
        ));
        let wt = cli.worktree("admission");
        let mut command = Command::cargo_bin("grove").unwrap();
        command
            .current_dir(&wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .env("GROVE_PORT_RANGE", cli.port_range())
            .env("GROVE_LOAD", load)
            .env("GROVE_CORES", "4")
            .arg("run");
        if heavy {
            command.arg("--heavy");
        }
        let out = command
            .args(["--", "sh", "-c", "echo $GROVE_SLUG > ran; exit 7"])
            .assert()
            .code(code)
            .get_output()
            .clone();
        assert_eq!(
            wt.join("ran").exists(),
            started,
            "heavy={heavy}, load={load}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        if heavy && !started {
            assert!(stderr.contains("admission"), "{stderr}");
            if load != "NaN" {
                assert!(stderr.contains("timed out"), "{stderr}");
            }
        }
        if started {
            assert_eq!(
                std::fs::read_to_string(wt.join("ran")).unwrap().trim(),
                "admission"
            );
        }
        if !heavy {
            assert!(!stderr.contains("admission:"), "{stderr}");
        }
    }
}

#[test]
fn cancelling_heavy_admission_never_starts_the_child() {
    use std::io::{BufRead, BufReader};
    for signal in [
        rustix::process::Signal::TERM,
        rustix::process::Signal::INT,
        rustix::process::Signal::HUP,
    ] {
        let cli = Cli::new();
        let wt = cli.worktree("cancel_admission");
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("grove"))
            .current_dir(&wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .env("GROVE_PORT_RANGE", cli.port_range())
            .env("GROVE_LOAD", "100")
            .env("GROVE_CORES", "4")
            .args(["run", "--heavy", "--", "touch", "ran"])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let waiting = line.contains("admission: waiting");
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_raw(child.id() as i32).unwrap(),
            signal,
        );
        assert_eq!(child.wait().unwrap().code(), Some(128 + signal.as_raw()));
        std::io::Read::read_to_string(&mut output, &mut line).unwrap();
        assert!(
            line.contains("grove: killed while waiting for load admission, nothing started"),
            "{line}"
        );
        assert!(waiting, "expected admission wait, got {line}");
        assert!(!wt.join("ran").exists());
    }
}

#[test]
fn run_forwards_signals_and_preserves_child_last_words() {
    use std::os::unix::process::CommandExt;
    for heavy in [false, true] {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            for group in [false, true] {
                let cli = Cli::new();
                let wt = cli.worktree("forward");
                let log = std::fs::File::create(wt.join("stderr")).unwrap();
                let mut command =
                    std::process::Command::new(assert_cmd::cargo::cargo_bin!("grove"));
                command
                    .current_dir(&wt)
                    .env("GROVE_STATE_DIR", cli.state.path())
                    .env("GROVE_PORT_RANGE", cli.port_range())
                    .env("GROVE_LOAD", "0")
                    .arg("run");
                if heavy {
                    command.arg("--heavy");
                }
                let mut child = command
                    .args([
                        "--",
                        "python3",
                        "-c",
                        r#"
import signal, pathlib, sys, time
def stop(signum, frame):
    pathlib.Path("received").write_text(str(signum))
    print("child last words", file=sys.stderr, flush=True)
    sys.exit(7)
for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(sig, stop)
pathlib.Path("ready").touch()
while True:
    time.sleep(0.05)
"#,
                    ])
                    .process_group(0)
                    .stdin(std::process::Stdio::null())
                    .stderr(log)
                    .spawn()
                    .unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                while !wt.join("ready").exists() {
                    assert!(std::time::Instant::now() < deadline, "child never ready");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                let target = child.id() as i32 * if group { -1 } else { 1 };
                unsafe {
                    libc::kill(target, signal);
                }
                let status = loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        break status;
                    }
                    if std::time::Instant::now() >= deadline {
                        unsafe {
                            libc::kill(-(child.id() as i32), libc::SIGKILL);
                        }
                        panic!("grove did not exit");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                };
                let stderr = std::fs::read_to_string(wt.join("stderr")).unwrap();
                assert_eq!(status.code(), Some(128 + signal), "{stderr}");
                assert_eq!(
                    std::fs::read_to_string(wt.join("received")).unwrap(),
                    signal.to_string()
                );
                assert!(stderr.contains("child last words"), "{stderr}");
                let name = match signal {
                    libc::SIGTERM => "SIGTERM",
                    libc::SIGINT => "SIGINT",
                    _ => "SIGHUP",
                };
                assert!(
                    stderr.contains(&format!("grove: got {name} after ")),
                    "{stderr}"
                );
                assert!(
                    stderr.contains("s, forwarded to child (exit 7)"),
                    "{stderr}"
                );
            }
        }
    }
}

fn stopped_resource_fixture(
    port: u16,
    image: &str,
    bindings: serde_json::Value,
    args: &str,
) -> Cli {
    let config = resource_seed_config(port, "echo seed >> seeded.log");
    let config = if args.is_empty() {
        config
    } else {
        config.replace(
            &format!("image = \"{image}\""),
            &format!("image = \"{image}\"\n{args}"),
        )
    };
    let cli = Cli::with_fake_docker(&config, "stopped-resource");
    let docker = cli.docker.as_ref().expect("docker");
    let inspect = serde_json::json!([{
        "Id": "stopped-resource",
        "State": {"Running": false, "ExitCode": 137},
        "Config": {"Image": image, "Cmd": if args.is_empty() { serde_json::Value::Null } else { serde_json::json!(["--replSet", "rs0", "--wiredTigerCacheSizeGB", "0.5"]) }},
        "HostConfig": {"Ulimits": [], "PortBindings": bindings}
    }]);
    std::fs::write(&docker.inspect, inspect.to_string()).expect("inspect fixture");
    std::fs::write(
        &docker.program,
        r#"#!/bin/sh
root=$(dirname "$GROVE_DOCKER_INSPECT")
printf '%s\n' "$*" >> "$root/docker-calls"
case "$1" in
  inspect) cat "$GROVE_DOCKER_INSPECT" ;;
  start)
    if [ -f "$root/fail-start" ]; then echo 'start failed deliberately' >&2; exit 42; fi
    s=$(sed 's/"Running":false/"Running":true/' "$GROVE_DOCKER_INSPECT"); printf '%s' "$s" > "$GROVE_DOCKER_INSPECT"
    touch "$root/start-requested"
    i=0
    while [ ! -f "$root/port-ready" ] && [ "$i" -lt 500 ]; do
      sleep 0.01; i=$((i + 1))
    done
    test -f "$root/port-ready"
    ;;
  run) echo 'unexpected replacement container' >&2; exit 91 ;;
  *) exit 0 ;;
esac
"#,
    )
    .expect("docker script");
    cli
}

#[test]
fn up_restarts_a_compatible_stopped_resource_without_recreating_it() {
    let reservation = TcpListener::bind("127.0.0.1:0").expect("reserve port");
    let port = reservation.local_addr().expect("address").port();
    let bindings = serde_json::json!({format!("{port}/tcp"): [
        {"HostIp": "", "HostPort": port.to_string()}
    ]});
    let cli = stopped_resource_fixture(
        port,
        "mongo:8",
        bindings,
        "args = [\"--replSet\", \"rs0\"]\n",
    );
    let wt = cli.worktree("resource_recovery");
    cli.run(&wt, &["up"]).success();
    let root = cli.state.path().to_path_buf();
    let (stop, stopped) = std::sync::mpsc::channel();
    drop(reservation);
    let server = std::thread::spawn(move || {
        while !root.join("start-requested").exists() {
            match stopped.recv_timeout(std::time::Duration::from_millis(10)) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                _ => return,
            }
        }
        let _listener = TcpListener::bind(("127.0.0.1", port)).expect("resource port");
        std::fs::write(root.join("port-ready"), "ready").expect("ready");
        let _ = stopped.recv_timeout(std::time::Duration::from_secs(15));
    });
    let result = cli.run(&wt, &["up"]);
    let _ = stop.send(());
    server.join().expect("server");
    result.success();
    assert_eq!(
        std::fs::read_to_string(wt.join("seeded.log")).expect("seed count"),
        "seed\n"
    );
    let calls = std::fs::read_to_string(cli.state.path().join("docker-calls")).expect("calls");
    assert!(
        calls.lines().any(|line| line == "start stopped-resource"),
        "{calls}"
    );
    assert!(
        !calls.lines().any(|line| line.starts_with("run ")),
        "{calls}"
    );
}

#[test]
fn up_refuses_stopped_resources_with_a_different_image_or_port_binding() {
    for (image, bindings) in [
        (
            "mongo:7",
            serde_json::json!({"0/tcp": [{"HostIp":"", "HostPort":"0"}]}),
        ),
        (
            "mongo:8",
            serde_json::json!({"0/tcp": [{"HostIp":"", "HostPort":"1234"}]}),
        ),
        (
            "mongo:8",
            serde_json::json!({"1234/tcp": [{"HostIp":"", "HostPort":"0"}]}),
        ),
        (
            "mongo:8",
            serde_json::json!({"0/tcp": [{"HostIp":"192.0.2.1", "HostPort":"0"}]}),
        ),
    ] {
        let cli = stopped_resource_fixture(0, image, bindings, "");
        let wt = cli.worktree("resource_mismatch");
        let result = cli.run(&wt, &["up"]).failure();
        let stderr = String::from_utf8_lossy(&result.get_output().stderr);
        assert!(stderr.contains("does not match"), "{stderr}");
        let calls = std::fs::read_to_string(cli.state.path().join("docker-calls")).expect("calls");
        assert!(
            !calls
                .lines()
                .any(|line| line.starts_with("start ") || line.starts_with("run ")),
            "{calls}"
        );
    }
}

#[test]
fn failed_resource_restart_does_not_create_a_replacement() {
    let cli = stopped_resource_fixture(
        0,
        "mongo:8",
        serde_json::json!({
            "0/tcp": [{"HostIp":"", "HostPort":"0"}]
        }),
        "",
    );
    std::fs::write(cli.state.path().join("fail-start"), "fail").expect("failure mode");
    let wt = cli.worktree("resource_start_failure");
    let result = cli.run(&wt, &["up"]).failure();
    let stderr = String::from_utf8_lossy(&result.get_output().stderr);
    assert!(stderr.contains("start failed deliberately"), "{stderr}");
    let calls = std::fs::read_to_string(cli.state.path().join("docker-calls")).expect("calls");
    assert!(
        !calls.lines().any(|line| line.starts_with("run ")),
        "{calls}"
    );
}

#[test]
fn long_database_names_are_bounded_stable_and_used_by_seed_env_and_registry() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("database listener");
    let port = listener.local_addr().expect("address").port();
    let config = format!(
        r#"
version = 1
[[resource]]
name = "mongo"
kind = "docker-shared"
port = {port}
db_name = "app_{{{{ slug }}}}"
[[secrets]]
from = "backend/.env.local"
into = "backend/.env.local"
[secrets.set]
DATABASE_NAME = "{{{{ db.name }}}}"
[[seed]]
name = "record"
command = "printf '%s' '{{{{ db.name }}}}' > seed-db.txt"
"#
    );
    let cli = Cli::with_config(&config);
    let long_prefix = "feature_".to_owned() + &"long_branch_".repeat(6);
    let slugs = [
        "x".repeat(59),
        "x".repeat(60),
        format!("{long_prefix}a"),
        format!("{long_prefix}b"),
    ];
    let mut names = Vec::new();
    for slug in &slugs {
        let wt = cli.worktree(slug);
        cli.run(&wt, &["up"]).success();
        let entry = registry_of(&cli)
            .get(&wt)
            .expect("registry")
            .expect("instance");
        let name = entry.db_name.expect("database name");
        assert!(name.len() <= 63, "{} bytes: {name}", name.len());
        if slug.len() == 59 {
            assert_eq!(name, format!("app_{slug}"));
        }
        assert_eq!(
            std::fs::read_to_string(wt.join("seed-db.txt")).expect("seed output"),
            name
        );
        let env = std::fs::read_to_string(wt.join("backend/.env.local")).expect("rendered env");
        assert!(
            env.lines()
                .any(|line| line == format!("DATABASE_NAME={name}")),
            "database env differs"
        );
        cli.run(&wt, &["up"]).success();
        assert_eq!(
            registry_of(&cli)
                .get(&wt)
                .expect("registry")
                .expect("instance")
                .db_name
                .as_deref(),
            Some(name.as_str())
        );
        names.push(name);
    }
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(
        unique.len(),
        names.len(),
        "long names share a truncated prefix but must differ"
    );
}

fn venv_worktree(cli: &Cli) -> std::path::PathBuf {
    let wt = cli.worktree("venv_before");
    std::fs::create_dir_all(wt.join("backend")).unwrap();
    std::fs::write(wt.join("backend/install.py"), r#"
import pathlib, sys, venv
root = pathlib.Path('.venv')
venv.EnvBuilder(with_pip=False).create(root)
if pathlib.Path('fail').exists():
    sys.exit(1)
script = root / 'bin' / 'probe'
if not script.exists():
    script.write_text('#!' + str(root.resolve() / 'bin' / 'python') + '\nimport sys\nprint(sys.prefix)\n')
    script.chmod(0o755)
with open('installs', 'a') as log:
    log.write('installed\n')
"#).unwrap();
    wt
}

const VENV_SETUP_CONFIG: &str = r#"
version = 1
[ports]
names = ["backend"]
[[service]]
name = "backend"
cwd = "backend"
setup = "python3 install.py"
command = "sleep 60"
"#;

#[test]
fn moved_worktree_rebuilds_its_real_venv_and_console_script() {
    for same_basename in [false, true] {
        let cli = Cli::with_config(VENV_SETUP_CONFIG);
        let wt = venv_worktree(&cli);
        cli.run(&wt, &["up"]).success();
        cli.run(&wt, &["down"]).success();
        let parent = wt.parent().unwrap().join("relocated");
        std::fs::create_dir_all(&parent).unwrap();
        let moved = parent.join(if same_basename {
            "venv_before"
        } else {
            "venv_after"
        });
        common::git(
            &cli.fx.main,
            &[
                "worktree",
                "move",
                wt.to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
        );
        cli.started.borrow_mut().push(moved.clone());
        assert!(
            std::process::Command::new(moved.join("backend/.venv/bin/probe"))
                .output()
                .is_err()
        );
        cli.run(&moved, &["up"]).success();
        let output = std::process::Command::new(moved.join("backend/.venv/bin/probe"))
            .output()
            .expect("relocated console script");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            moved
                .join("backend/.venv")
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
        );
        cli.run(&moved, &["up"]).success();
        assert_eq!(input_setup_runs(&moved), 2);
    }
}

#[test]
fn unrecorded_venv_rebuilds_once_and_failed_rebuild_restores_it() {
    let cli = Cli::with_config(VENV_SETUP_CONFIG);
    let wt = venv_worktree(&cli);
    let backend = wt.join("backend");
    assert!(
        std::process::Command::new("python3")
            .arg("install.py")
            .current_dir(&backend)
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(backend.join(".venv/preserved"), "old install").unwrap();
    std::fs::write(backend.join("fail"), "fail").unwrap();
    cli.run(&wt, &["up"]).failure();
    assert_eq!(
        std::fs::read_to_string(backend.join(".venv/preserved")).unwrap(),
        "old install"
    );
    assert!(!backend.join(".venv/.grove-setup-path").exists());
    std::fs::remove_file(backend.join("fail")).unwrap();
    cli.run(&wt, &["up"]).success();
    assert!(!backend.join(".venv/preserved").exists());
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 2);
}

#[test]
fn resource_inspect_failure_never_creates_or_starts_a_container() {
    let cli = stopped_resource_fixture(0, "mongo:8", serde_json::json!({}), "");
    cli.docker.as_ref().unwrap().set_unreadable_inspect();
    let wt = cli.worktree("inspect_failure");
    cli.run(&wt, &["up"]).failure();
    let calls = std::fs::read_to_string(cli.state.path().join("docker-calls")).unwrap();
    assert!(
        calls.lines().all(|line| line.starts_with("inspect ")),
        "{calls}"
    );
}

#[test]
fn running_resource_reports_progress_waiting_for_its_port_without_starting_again() {
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    let cli = stopped_resource_fixture(
        port,
        "mongo:8",
        serde_json::json!({format!("{port}/tcp"): [{"HostIp":"127.0.0.1", "HostPort":port.to_string()}]}),
        "",
    );
    let docker = cli.docker.as_ref().unwrap();
    let mut fixture: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&docker.inspect).unwrap()).unwrap();
    fixture[0]["State"]["Running"] = true.into();
    std::fs::write(&docker.inspect, fixture.to_string()).unwrap();
    let root = cli.state.path().to_owned();
    let (stop, stopped) = std::sync::mpsc::channel();
    drop(reservation);
    let server = std::thread::spawn(move || {
        while !root.join("docker-calls").exists() {
            match stopped.recv_timeout(std::time::Duration::from_millis(10)) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                _ => return,
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let _ = stopped.recv_timeout(std::time::Duration::from_secs(15));
    });
    let wt = cli.worktree("running_resource");
    let result = cli.run_env(&wt, &[("GROVE_HEARTBEAT_SECS", "0.05")], &["up"]);
    let _ = stop.send(());
    server.join().unwrap();
    let output = result.success().get_output().clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "resource mongo: waiting for host port {port}: still waiting (0s)"
        )),
        "{stderr}"
    );
    let calls = std::fs::read_to_string(cli.state.path().join("docker-calls")).unwrap();
    assert!(
        calls.lines().all(|line| line.starts_with("inspect ")),
        "{calls}"
    );
}

#[test]
fn symlinked_empty_venv_is_refused_before_setup_can_modify_its_target() {
    let cli = Cli::with_config(VENV_SETUP_CONFIG);
    let wt = venv_worktree(&cli);
    let external = TempDir::new().unwrap();
    std::os::unix::fs::symlink(external.path(), wt.join("backend/.venv")).unwrap();
    cli.run(&wt, &["up"]).failure();
    assert_eq!(std::fs::read_dir(external.path()).unwrap().count(), 0);
    assert!(!wt.join("backend/installs").exists());
}

/// Docker is the external boundary; the real CLI, state files, TCP port and
/// child-process ordering stay under test.
struct InitResourceRig {
    cli: Cli,
    stop: Option<std::sync::mpsc::Sender<()>>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl InitResourceRig {
    fn new() -> Self {
        Self::with_delayed_port(false)
    }

    fn with_delayed_port(delayed: bool) -> Self {
        Self::build(delayed, &[])
    }

    fn with_args(args: &[&str]) -> Self {
        Self::build(false, args)
    }

    fn build(delayed: bool, args: &[&str]) -> Self {
        let toml_args = if args.is_empty() {
            String::new()
        } else {
            format!("args = {}\n", serde_json::json!(args))
        };
        let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reservation.local_addr().unwrap().port();
        let config = format!(
            "{}\n[[service]]\nname = 'worker'\nsetup = 'touch setup-ran'\ncommand = 'touch service-ran; sleep 60'\n",
            resource_seed_config(port, "touch seed-ran").replace(
                &format!("port = {port}"),
                &format!("{toml_args}port = {port}\ninit = 'initialize()'")
            )
        );
        let cli = Cli::with_fake_docker(&config, "init-container");
        let docker = cli.docker.as_ref().unwrap();
        let inspect = serde_json::json!([{
            "Id": "init-container", "State": {"Running": false, "ExitCode": 0},
            "Config": {"Image": "mongo:8", "Cmd": if args.is_empty() { serde_json::Value::Null } else { serde_json::json!(args) }},
            "HostConfig": {"PortBindings": {format!("{port}/tcp"): [
                {"HostIp": "127.0.0.1", "HostPort": port.to_string()}
            ]}}
        }]);
        std::fs::write(&docker.inspect, inspect.to_string()).unwrap();
        std::fs::write(
            &docker.program,
            r#"#!/bin/sh
root=$(dirname "$GROVE_DOCKER_INSPECT")
case "$1" in
 inspect) cat "$GROVE_DOCKER_INSPECT" ;;
 start|run)
  if [ "$1" = run ]; then echo init-container; fi
  s=$(sed 's/"Running":false/"Running":true/' "$GROVE_DOCKER_INSPECT"); printf '%s' "$s" > "$GROVE_DOCKER_INSPECT"
  touch "$root/start-requested"
  if [ -f "$root/delay-port" ]; then exit 0; fi
  i=0
  while [ ! -f "$root/port-ready" ] && [ "$i" -lt 500 ]; do
   sleep 0.01; i=$((i + 1))
  done
  test -f "$root/port-ready" ;;
 logs) cat "$root/docker.log" ;;
 exec)
  echo attempt >> "$root/init-attempts"
  echo "$*" >> "$root/init-argv"
  if [ -f "$root/refuse-init" ] && [ "$(cat "$root/refuse-init")" -gt 0 ]; then
   echo $(($(cat "$root/refuse-init") - 1)) > "$root/refuse-init"
   echo 'MongoNetworkError: connect ECONNREFUSED 127.0.0.1:27017' >&2; exit 1
  fi
  if [ -f "$root/fail-init" ]; then echo 'initialization deliberately failed' >&2; exit 42; fi
  if ! mkdir "$root/init-active"; then echo overlap >&2; exit 43; fi
  sleep 0.2
  rmdir "$root/init-active"
  touch "$root/init-succeeded" ;;
 *) exit 91 ;;
esac
"#,
        )
        .unwrap();
        std::fs::write(cli.state.path().join("fail-init"), "").unwrap();
        let root = cli.state.path().to_path_buf();
        if delayed {
            std::fs::write(root.join("delay-port"), "").unwrap();
        } else {
            std::fs::write(root.join("allow-listen"), "").unwrap();
        }
        let (stop, stopped) = std::sync::mpsc::channel();
        drop(reservation);
        let server = std::thread::spawn(move || {
            while !root.join("start-requested").exists() || !root.join("allow-listen").exists() {
                if stopped
                    .recv_timeout(std::time::Duration::from_millis(10))
                    .is_ok()
                {
                    return;
                }
            }
            let _listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
            let mut running = inspect;
            running[0]["State"]["Running"] = true.into();
            std::fs::write(root.join("docker-inspect.json"), running.to_string()).unwrap();
            std::fs::write(root.join("port-ready"), "").unwrap();
            let _ = stopped.recv();
        });
        Self {
            cli,
            stop: Some(stop),
            server: Some(server),
        }
    }
}

impl Drop for InitResourceRig {
    fn drop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.server.take().unwrap().join().unwrap();
    }
}

#[test]
fn docker_and_mongosh_waits_report_progress_without_printing_arguments() {
    for (pattern, notice) in [
        (
            "inspect) cat",
            "shared resource: docker inspect: still waiting (0s)",
        ),
        (
            "start|run)\n",
            "shared resource: docker start: still waiting (0s)",
        ),
        ("exec)\n", "waiting for mongosh initialization"),
    ] {
        let rig = InitResourceRig::new();
        std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
        let program = &rig.cli.docker.as_ref().unwrap().program;
        let body = std::fs::read_to_string(program).unwrap();
        let delayed = pattern.replacen(')', ") sleep 0.3;", 1);
        std::fs::write(program, body.replace(pattern, &delayed)).unwrap();
        let wt = rig.cli.worktree("docker_progress");
        let output = rig
            .cli
            .run_env(&wt, &[("GROVE_HEARTBEAT_SECS", "0.05")], &["up"])
            .success()
            .get_output()
            .clone();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(notice), "{stderr}");
        assert!(!stderr.contains("HOME=/tmp"), "{stderr}");
        assert!(!stderr.contains("initialize()"), "{stderr}");
    }
}

#[test]
fn resource_init_has_one_heartbeat_while_checking_a_refused_connection() {
    let rig = InitResourceRig::new();
    let root = rig.cli.state.path();
    std::fs::remove_file(root.join("fail-init")).unwrap();
    std::fs::write(root.join("refuse-init"), "1").unwrap();
    let program = &rig.cli.docker.as_ref().unwrap().program;
    let body = std::fs::read_to_string(program).unwrap();
    std::fs::write(
        program,
        body.replace(
            "inspect) cat",
            "inspect) if [ -f \"$root/init-attempts\" ]; then sleep 0.3; fi; cat",
        ),
    )
    .unwrap();
    let wt = rig.cli.worktree("init_heartbeat");
    let output = rig
        .cli
        .run_env(&wt, &[("GROVE_HEARTBEAT_SECS", "0.05")], &["up"])
        .success()
        .get_output()
        .clone();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let init = stderr.split("started shared mongo").next().unwrap();
    assert!(
        init.contains("waiting for mongosh initialization"),
        "{stderr}"
    );
    assert!(
        !init.contains("shared resource: docker inspect: still waiting"),
        "{stderr}"
    );
}

#[test]
fn failed_resource_init_blocks_work_and_retries_after_the_port_opens() {
    let rig = InitResourceRig::new();
    let wt = rig.cli.worktree("init_retry");
    for _ in 0..2 {
        let output = rig.cli.run(&wt, &["up"]).failure().get_output().clone();
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("initialization deliberately failed")
        );
        for path in ["setup-ran", "seed-ran", "service-ran"] {
            assert!(!wt.join(path).exists(), "{path} ran before init succeeded");
        }
    }
    std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
    rig.cli.run(&wt, &["up"]).success();
    assert!(wt.join("setup-ran").exists());
    assert!(wt.join("seed-ran").exists());
    rig.cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(rig.cli.state.path().join("init-attempts"))
            .unwrap()
            .lines()
            .count(),
        3
    );
}

#[test]
fn pending_resource_init_does_not_follow_a_replaced_container_or_external_port() {
    for replacement in ["different-container", "external"] {
        let rig = InitResourceRig::new();
        let wt = rig.cli.worktree("init_identity");
        rig.cli.run(&wt, &["up"]).failure();
        let docker = rig.cli.docker.as_ref().unwrap();
        if replacement == "external" {
            std::fs::write(&docker.inspect, "[]").unwrap();
        } else {
            docker.set_container(replacement, true, 0, None);
        }
        // fail-init remains present: any accidental exec would fail this up.
        rig.cli.run(&wt, &["up"]).success();
        assert_eq!(
            std::fs::read_to_string(rig.cli.state.path().join("init-attempts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}

#[test]
fn pending_resource_init_fails_closed_when_docker_cannot_confirm_ownership() {
    let rig = InitResourceRig::new();
    let wt = rig.cli.worktree("init_unknown");
    rig.cli.run(&wt, &["up"]).failure();
    rig.cli.docker.as_ref().unwrap().set_unreadable_inspect();
    rig.cli.run(&wt, &["up"]).failure();
    assert!(!wt.join("setup-ran").exists());
    assert_eq!(
        std::fs::read_to_string(rig.cli.state.path().join("init-attempts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn concurrent_worktrees_complete_pending_resource_init_only_once() {
    let rig = InitResourceRig::new();
    let first = rig.cli.worktree("init_first");
    let second = rig.cli.worktree("init_second");
    rig.cli.run(&first, &["up"]).failure();
    std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
    let docker = rig.cli.docker.as_ref().unwrap();
    let mut children = Vec::new();
    for wt in [&first, &second] {
        children.push(
            std::process::Command::new(assert_cmd::cargo::cargo_bin!("grove"))
                .current_dir(wt)
                .env("GROVE_STATE_DIR", rig.cli.state.path())
                .env("GROVE_PORT_RANGE", rig.cli.port_range())
                .env("GROVE_DOCKER", &docker.program)
                .env("PATH", rig.cli.client_path())
                .env("GROVE_DOCKER_INSPECT", &docker.inspect)
                .args(["up"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(first.join("seed-ran").exists());
    assert!(second.join("seed-ran").exists());
    assert_eq!(
        std::fs::read_to_string(rig.cli.state.path().join("init-attempts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn resource_init_retries_after_startup_readiness_timed_out() {
    let rig = InitResourceRig::with_delayed_port(true);
    let wt = rig.cli.worktree("init_late_port");
    let output = rig.cli.run(&wt, &["up"]).failure().get_output().clone();
    assert!(String::from_utf8_lossy(&output.stderr).contains("never answered on port"));
    std::fs::write(rig.cli.state.path().join("allow-listen"), "").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !rig.cli.state.path().join("port-ready").exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    rig.cli.run(&wt, &["up"]).failure();
    assert!(!wt.join("seed-ran").exists());
    std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
    rig.cli.run(&wt, &["up"]).success();
    assert!(wt.join("seed-ran").exists());
}

#[test]
fn newly_created_resource_keeps_init_pending_until_success() {
    let rig = InitResourceRig::new();
    std::fs::write(&rig.cli.docker.as_ref().unwrap().inspect, "[]").unwrap();
    let wt = rig.cli.worktree("init_created");
    rig.cli.run(&wt, &["up"]).failure();
    assert!(!wt.join("setup-ran").exists());
    std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
    rig.cli.run(&wt, &["up"]).success();
    assert!(wt.join("seed-ran").exists());
    assert_eq!(
        std::fs::read_to_string(rig.cli.state.path().join("init-attempts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

/// Docker's port forwarder answers on the host before mongod listens inside the
/// container, so the first init can be refused. That is "not ready yet", not failure.
#[test]
fn resource_init_waits_out_a_server_that_is_not_listening_yet() {
    let rig = InitResourceRig::new();
    std::fs::write(&rig.cli.docker.as_ref().unwrap().inspect, "[]").unwrap();
    std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
    std::fs::write(rig.cli.state.path().join("refuse-init"), "2").unwrap();
    let wt = rig.cli.worktree("init_not_listening");

    rig.cli.run(&wt, &["up"]).success();

    assert!(wt.join("seed-ran").exists());
    assert_eq!(
        std::fs::read_to_string(rig.cli.state.path().join("init-attempts"))
            .unwrap()
            .lines()
            .count(),
        3
    );
}

/// A mongod that dies while init waits for it (the entrypoint exiting 1, an OOM kill)
/// ends the wait at once, with the exit code, instead of waiting out the ceiling.
#[test]
fn resource_init_stops_waiting_when_the_container_exits() {
    let rig = InitResourceRig::new();
    std::fs::write(&rig.cli.docker.as_ref().unwrap().inspect, "[]").unwrap();
    std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
    std::fs::write(rig.cli.state.path().join("refuse-init"), "100000").unwrap();
    let root = rig.cli.state.path().to_path_buf();
    write_container_log(&root);
    let killer = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !root.join("init-attempts").exists() {
            assert!(std::time::Instant::now() < deadline, "init never ran");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let path = root.join("docker-inspect.json");
        let mut inspect: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        inspect[0]["State"]["Running"] = false.into();
        inspect[0]["State"]["ExitCode"] = 1.into();
        std::fs::write(&path, inspect.to_string()).unwrap();
    });
    let wt = rig.cli.worktree("init_container_exits");
    let began = std::time::Instant::now();

    let output = rig.cli.run(&wt, &["up"]).failure().get_output().clone();
    killer.join().unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("exited with code 1 before it accepted connections"),
        "{stderr}"
    );
    assert!(stderr.contains("docker logs --tail 50"), "{stderr}");
    assert_carries_log_tail(&stderr);
    assert!(began.elapsed() < std::time::Duration::from_secs(20));
    assert!(!wt.join("seed-ran").exists());
}

/// Thirty numbered lines in the fake container's log, so an error can be checked for
/// carrying the last twenty and not the rest.
fn write_container_log(root: &Path) {
    let lines: String = (1..=30)
        .map(|n| format!("mongod log line {n:02}\n"))
        .collect();
    std::fs::write(root.join("docker.log"), lines).unwrap();
}

fn assert_carries_log_tail(stderr: &str) {
    assert!(
        stderr.contains("last 20 lines of container grove-mongo"),
        "{stderr}"
    );
    assert!(stderr.contains("mongod log line 11"), "{stderr}");
    assert!(stderr.contains("mongod log line 30"), "{stderr}");
    assert!(!stderr.contains("mongod log line 10"), "{stderr}");
}

/// Mark the fake container stopped with `code` once `ready` exists under `root`.
fn kill_container_when(root: &Path, ready: &'static str, code: i64) -> std::thread::JoinHandle<()> {
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !root.join(ready).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "{ready} never appeared"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        let path = root.join("docker-inspect.json");
        let mut inspect: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        inspect[0]["State"]["Running"] = false.into();
        inspect[0]["State"]["ExitCode"] = code.into();
        std::fs::write(path, inspect.to_string()).unwrap();
    })
}

/// The shared mongod on the mac died with 133 (a WiredTiger fassert). A death while `up`
/// waits for the port it just started must end the wait with the reason, not a timeout.
#[test]
fn up_stops_waiting_for_a_resource_port_when_its_container_exits() {
    let rig = InitResourceRig::with_delayed_port(true);
    let root = rig.cli.state.path().to_path_buf();
    write_container_log(&root);
    let killer = kill_container_when(&root, "start-requested", 133);
    let wt = rig.cli.worktree("port_wait_container_exits");
    let began = std::time::Instant::now();

    let output = rig.cli.run(&wt, &["up"]).failure().get_output().clone();
    killer.join().unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`mongo` exited with code 133 while grove up was waiting for its port"),
        "{stderr}"
    );
    assert_carries_log_tail(&stderr);
    assert!(!stderr.contains("never answered on port"), "{stderr}");
    assert!(
        began.elapsed() < std::time::Duration::from_secs(8),
        "waited out the timeout"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("grove: ready"));
}

/// A VM forwarder (Colima's ssh, Docker Desktop's vpnkit) can accept on the host port after
/// the container behind it has exited, so an answering port is not proof of life.
#[test]
fn an_answering_port_does_not_hide_a_resource_container_that_exited() {
    let reservation = TcpListener::bind("127.0.0.1:0").expect("reserve port");
    let port = reservation.local_addr().expect("address").port();
    let bindings = serde_json::json!({format!("{port}/tcp"): [
        {"HostIp": "", "HostPort": port.to_string()}
    ]});
    let cli = stopped_resource_fixture(port, "mongo:8", bindings, "");
    let docker = cli.docker.as_ref().expect("docker");
    let script = std::fs::read_to_string(&docker.program).unwrap();
    // `start` succeeds but the container is dead again by the time grove looks.
    let script = script
        .lines()
        .filter(|line| !line.contains(r#"s/"Running":false/"Running":true/"#))
        .collect::<Vec<_>>()
        .join("\n")
        .replace(
            "  inspect) cat",
            "  logs) cat \"$root/docker.log\" ;;\n  inspect) cat",
        );
    std::fs::write(&docker.program, script + "\n").unwrap();
    let root = cli.state.path().to_path_buf();
    write_container_log(&root);
    drop(reservation);
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let server = {
        let root = root.clone();
        std::thread::spawn(move || {
            while !root.join("start-requested").exists() {
                if stopped
                    .recv_timeout(std::time::Duration::from_millis(10))
                    .is_ok()
                {
                    return;
                }
            }
            let _listener = TcpListener::bind(("127.0.0.1", port)).expect("forwarder");
            std::fs::write(root.join("port-ready"), "ready").expect("ready");
            let _ = stopped.recv_timeout(std::time::Duration::from_secs(15));
        })
    };
    let wt = cli.worktree("forwarded_dead_resource");

    let result = cli.run(&wt, &["up"]);
    let _ = stop.send(());
    server.join().expect("server");
    let output = result.failure().get_output().clone();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`mongo` exited with code 137 (killed: often out of memory) while grove up was waiting for its port"),
        "{stderr}"
    );
    assert_carries_log_tail(&stderr);
    assert!(!wt.join("seeded.log").exists());
}

/// Seed readiness waited 180s on a mongod that was already dead.
#[test]
fn seed_mongo_wait_stops_when_the_container_exits() {
    use std::os::unix::fs::PermissionsExt;
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let cli = Cli::with_fake_docker(&resource_seed_config(port, "touch seed-ran"), "live-mongo");
    let root = cli.state.path().to_path_buf();
    write_container_log(&root);
    // Reachable but never a writable primary: the probe keeps failing, and records that it ran.
    let client = root.join("mongosh");
    std::fs::write(
        &client,
        format!(
            "#!/bin/sh
touch '{}'
exit 1
",
            root.join("probed").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
    let killer = kill_container_when(&root, "probed", 133);
    let wt = cli.worktree("seed_container_exits");
    let began = std::time::Instant::now();

    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    killer.join().unwrap();
    drop(listener);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "`mongo` exited with code 133 while the seed was waiting for a writable primary"
        ),
        "{stderr}"
    );
    assert_carries_log_tail(&stderr);
    assert!(
        began.elapsed() < std::time::Duration::from_secs(20),
        "waited out the timeout"
    );
    assert!(!wt.join("seed-ran").exists());
}

#[test]
fn resource_init_reports_container_exit_for_non_connection_errors() {
    let rig = InitResourceRig::new();
    std::fs::write(rig.cli.docker.as_ref().unwrap().inspect.as_path(), "[]").unwrap();
    let root = rig.cli.state.path().to_path_buf();
    let docker = &rig.cli.docker.as_ref().unwrap().program;
    let body = std::fs::read_to_string(docker).unwrap();
    std::fs::write(
        docker,
        body.replace(
            "if [ -f \"$root/fail-init\" ]; then echo 'initialization deliberately failed' >&2; exit 42; fi",
            "if [ -f \"$root/fail-init\" ]; then sleep 0.2; echo 'initialization deliberately failed' >&2; exit 42; fi",
        ),
    )
    .unwrap();
    let killer = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !root.join("init-attempts").exists() {
            assert!(std::time::Instant::now() < deadline, "init never ran");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let path = root.join("docker-inspect.json");
        let mut inspect: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        inspect[0]["State"]["Running"] = false.into();
        inspect[0]["State"]["ExitCode"] = 125.into();
        std::fs::write(path, inspect.to_string()).unwrap();
    });
    let wt = rig.cli.worktree("init_non_connection_container_exits");

    let output = rig.cli.run(&wt, &["up"]).failure().get_output().clone();
    killer.join().unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("initialization deliberately failed"),
        "{stderr}"
    );
    assert!(stderr.contains("exited with code 125"), "{stderr}");
    assert!(stderr.contains("docker logs --tail 50"), "{stderr}");
    assert!(!wt.join("seed-ran").exists());
}

#[test]
fn a_real_resource_init_error_fails_without_waiting() {
    let rig = InitResourceRig::new();
    let wt = rig.cli.worktree("init_real_error");
    let began = std::time::Instant::now();

    let output = rig.cli.run(&wt, &["up"]).failure().get_output().clone();

    assert!(String::from_utf8_lossy(&output.stderr).contains("initialization deliberately failed"));
    assert!(began.elapsed() < std::time::Duration::from_secs(4));
    assert_eq!(
        std::fs::read_to_string(rig.cli.state.path().join("init-attempts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

/// mongosh runs inside the container, so it must target the port `args` gave mongod,
/// not mongosh's default 27017.
#[test]
fn resource_init_targets_the_port_mongod_was_given_in_args() {
    for (args, expected) in [
        (&["--port", "27117", "--replSet", "rs0"][..], Some("27117")),
        (&["--replSet", "rs0", "--port=27118"][..], Some("27118")),
        (&["--replSet", "rs0"][..], None),
    ] {
        let rig = InitResourceRig::with_args(args);
        std::fs::write(&rig.cli.docker.as_ref().unwrap().inspect, "[]").unwrap();
        std::fs::remove_file(rig.cli.state.path().join("fail-init")).unwrap();
        let wt = rig.cli.worktree("init_port");

        rig.cli.run(&wt, &["up"]).success();

        let argv = std::fs::read_to_string(rig.cli.state.path().join("init-argv")).unwrap();
        // mongosh keeps its logs under HOME, and the image's HOME is the data directory
        // the entrypoint chowns as it starts.
        assert!(
            argv.contains("exec -e HOME=/tmp init-container mongosh"),
            "{argv}"
        );
        match expected {
            Some(port) => assert!(
                argv.contains(&format!("mongosh --quiet --port {port} --eval")),
                "{argv}"
            ),
            None => assert!(!argv.contains("--port"), "{argv}"),
        }
    }
}

fn args_drift_fixture(listener: &TcpListener, args: &str, cmd: serde_json::Value) -> Cli {
    let port = listener.local_addr().expect("address").port();
    let config = resource_seed_config(port, "true")
        .replace(&format!("port = {port}"), &format!("{args}port = {port}"));
    let cli = Cli::with_fake_docker(&config, "drift-container-abcdef");
    let inspect = serde_json::json!([{
        "Id": "drift-container-abcdef",
        "State": {"Running": true, "ExitCode": 0},
        "Config": {"Image": "mongo:8", "Cmd": cmd},
        "HostConfig": {
            "Ulimits": [{"Name": "nofile", "Soft": NOFILE_LIMIT, "Hard": NOFILE_LIMIT}],
            "PortBindings": {format!("{port}/tcp"): [{"HostIp": "", "HostPort": port.to_string()}]}
        }
    }]);
    std::fs::write(&cli.docker.as_ref().unwrap().inspect, inspect.to_string()).unwrap();
    cli
}

#[test]
fn doctor_and_up_warn_when_a_managed_container_runs_other_args() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let cli = args_drift_fixture(
        &listener,
        "args = [\"--replSet\", \"rs0\"]\n",
        serde_json::json!(["mongod"]),
    );
    let wt = cli.worktree("args_drift");

    let output = cli.run(&wt, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("warn"), "{stdout}");
    assert!(
        stdout.contains("runs with args `mongod`, expected `--replSet rs0`"),
        "{stdout}"
    );
    assert!(stdout.contains("Preserve needed data"), "{stdout}");

    let output = cli.run(&wt, &["up"]).success();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(
        stderr.contains("runs with args `mongod`, expected `--replSet rs0`"),
        "{stderr}"
    );
}

#[test]
fn matching_args_and_an_image_default_command_are_not_drift() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    for (args, cmd) in [
        (
            "args = [\"--replSet\", \"rs0\"]\n",
            serde_json::json!(["--replSet", "rs0"]),
        ),
        (
            "args = [\"--replSet\", \"rs0\"]\n",
            serde_json::json!(["--replSet", "rs0", "--wiredTigerCacheSizeGB", "0.5"]),
        ),
        ("", serde_json::json!(["mongod"])),
    ] {
        let cli = args_drift_fixture(&listener, args, cmd);
        let wt = cli.worktree("args_ok");

        let output = cli.run(&wt, &["doctor"]).success();
        let stdout = String::from_utf8_lossy(&output.get_output().stdout);

        assert!(!stdout.contains("runs with args"), "{stdout}");
        assert!(
            stdout.contains(&format!("nofile={NOFILE_LIMIT}:{NOFILE_LIMIT}")),
            "{stdout}"
        );
    }
}

// Startup admission is exercised through real workers and OS locks. Removing the
// gate, moving it after setup, or leaking a slot to a service breaks these tests.
#[test]
fn startup_admission_is_opt_in_and_checks_load_before_setup() {
    for (heavy, load, threshold, succeeds) in [
        (true, "1", "", true),
        (true, "4", "", false),
        (true, "8", "max_load = 9\n", true),
        (false, "8", "", true),
        (true, "NaN", "", false),
    ] {
        let config = format!(
            "{}\n[admission]\n{threshold}timeout = \"100ms\"\n",
            CONFIG.replace(
                "name = \"web\"",
                "name = \"web\"\nsetup = \"touch setup-ran\""
            )
        );
        let cli = Cli::with_config(&config);
        let wt = cli.worktree("startup");
        let mut command = Command::cargo_bin("grove").unwrap();
        command
            .current_dir(&wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .env("GROVE_PORT_RANGE", cli.port_range())
            .env("GROVE_LOAD", load)
            .env("GROVE_CORES", "4")
            .arg("up");
        if heavy {
            command.arg("--heavy");
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), succeeds, "{stderr}");
        assert_eq!(wt.join("setup-ran").exists(), succeeds, "{stderr}");
        if heavy {
            assert!(stderr.contains("timing: startup queue:"), "{stderr}");
            if !succeeds {
                assert!(
                    stderr.contains(if load == "NaN" {
                        "valid load"
                    } else {
                        "timed out"
                    }),
                    "{stderr}"
                );
            }
        } else {
            assert!(!stderr.contains("startup queue"), "{stderr}");
        }
    }
}

struct StartupChild(std::process::Child, std::path::PathBuf, std::path::PathBuf);
impl Drop for StartupChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            // SAFETY: this unreaped worker and process group belong to the test.
            unsafe {
                libc::kill(-(self.0.id() as i32), libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
        let _ = Command::cargo_bin("grove")
            .unwrap()
            .current_dir(&self.1)
            .env("GROVE_STATE_DIR", &self.2)
            .arg("down")
            .output();
    }
}

fn startup_worker(cli: &Cli, wt: &Path, state: &Path, load: &str) -> StartupChild {
    use std::os::unix::process::CommandExt;
    let log = std::fs::File::create(wt.join("startup-test.log")).unwrap();
    StartupChild(
        std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
            .current_dir(wt)
            .env("GROVE_STATE_DIR", state)
            .env("GROVE_PORT_RANGE", cli.port_range())
            .env("GROVE_LOAD", load)
            .env("GROVE_CORES", "4")
            .args(["up", "--heavy", "--up-log-child"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .process_group(0)
            .spawn()
            .unwrap(),
        wt.to_path_buf(),
        state.to_path_buf(),
    )
}

fn startup_wait(wt: &Path, marker: &str, child: &mut StartupChild) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !wt.join(marker).exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "worker exited: {}",
            std::fs::read_to_string(wt.join("startup-test.log")).unwrap()
        );
        assert!(std::time::Instant::now() < deadline, "waiting for {marker}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn startup_admission_limits_separate_repos_and_releases_slots_before_service_exit() {
    let config = format!("{}\n[admission]\ntimeout = \"200ms\"\n", CONFIG.replace(
        "name = \"web\"", "name = \"web\"\nsetup = \"touch entered; while ! test -f release; do sleep 0.05; done\""));
    let a = Cli::with_config(&config);
    let b = Cli::with_config(&config);
    let aw = a.worktree("first");
    let bw = b.worktree("second");
    let cw = a.worktree("third");
    let mut first = startup_worker(&a, &aw, a.state.path(), "0");
    startup_wait(&aw, "entered", &mut first);
    let mut second = startup_worker(&b, &bw, a.state.path(), "0");
    startup_wait(&bw, "entered", &mut second);
    let mut third = startup_worker(&a, &cw, a.state.path(), "0");
    assert!(!third.0.wait().unwrap().success());
    assert!(!cw.join("entered").exists());
    assert!(
        std::fs::read_to_string(cw.join("startup-test.log"))
            .unwrap()
            .contains("timed out")
    );
    std::fs::write(aw.join("release"), "").unwrap();
    assert!(first.0.wait().unwrap().success());
    std::fs::write(cw.join("release"), "").unwrap();
    let mut next = startup_worker(&a, &cw, a.state.path(), "0");
    assert!(
        next.0.wait().unwrap().success(),
        "slot inherited by running service"
    );
    std::fs::write(bw.join("release"), "").unwrap();
    assert!(second.0.wait().unwrap().success());
    Command::cargo_bin("grove")
        .unwrap()
        .current_dir(&bw)
        .env("GROVE_STATE_DIR", a.state.path())
        .arg("down")
        .assert()
        .success();
}

#[test]
fn startup_admission_does_not_reserve_capacity_while_waiting_for_load() {
    let cli = Cli::with_config(&format!("{CONFIG}\n[admission]\ntimeout = \"60s\"\n"));
    let waiting = cli.worktree("loaded");
    let mut loaded = startup_worker(&cli, &waiting, cli.state.path(), "8");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(waiting.join("startup-test.log")).unwrap();
        if log.contains("startup admission: waiting") {
            break;
        }
        assert!(loaded.0.try_wait().unwrap().is_none(), "{log}");
        assert!(std::time::Instant::now() < deadline, "{log}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // Both slots must remain available to low-load attempts. Block at readiness,
    // after setup, to also prove the reservation lasts until health passes.
    let config = format!("{}\n[admission]\ntimeout = \"200ms\"\n", CONFIG.replace(
        "python3 -u -m http.server {{ port.web }}",
        "touch service-started; while ! test -f ready; do sleep 0.05; done; exec python3 -u -m http.server {{ port.web }}"));
    let other = Cli::with_config(&config);
    let aw = other.worktree("ready_a");
    let bw = other.worktree("ready_b");
    let cw = other.worktree("ready_c");
    let mut a = startup_worker(&other, &aw, cli.state.path(), "0");
    startup_wait(&aw, "service-started", &mut a);
    let mut b = startup_worker(&other, &bw, cli.state.path(), "0");
    startup_wait(&bw, "service-started", &mut b);
    assert!(
        loaded.0.try_wait().unwrap().is_none(),
        "load waiter ended before capacity proof"
    );
    let mut c = startup_worker(&other, &cw, cli.state.path(), "0");
    assert!(!c.0.wait().unwrap().success());
    assert!(!cw.join("service-started").exists());
    for wt in [&aw, &bw] {
        std::fs::write(wt.join("ready"), "").unwrap();
    }
    assert!(a.0.wait().unwrap().success());
    assert!(b.0.wait().unwrap().success());
    for wt in [&aw, &bw] {
        Command::cargo_bin("grove")
            .unwrap()
            .current_dir(wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .arg("down")
            .assert()
            .success();
    }
}

#[test]
fn startup_admission_releases_slots_on_setup_failure_and_worker_death() {
    let config = format!(
        "{}\n[admission]\ntimeout = \"200ms\"\n",
        CONFIG.replace(
            "name = \"web\"",
            "name = \"web\"\nsetup = \"touch entered; test ! -f fail; exit 19\""
        )
    );
    let cli = Cli::with_config(&config);
    for index in 0..3 {
        let wt = cli.worktree(&format!("failure_{index}"));
        let mut worker = startup_worker(&cli, &wt, cli.state.path(), "0");
        assert!(!worker.0.wait().unwrap().success());
        assert!(
            wt.join("entered").exists(),
            "earlier failure leaked its slot"
        );
    }
    let config = format!("{}\n[admission]\ntimeout = \"200ms\"\n", CONFIG.replace(
        "name = \"web\"", "name = \"web\"\nsetup = \"touch entered; while ! test -f release; do sleep 0.05; done\""));
    let other = Cli::with_config(&config);
    for (index, signal) in [libc::SIGTERM, libc::SIGINT, libc::SIGKILL]
        .into_iter()
        .enumerate()
    {
        let wt = other.worktree(&format!("cancel_{index}"));
        let mut worker = startup_worker(&other, &wt, cli.state.path(), "0");
        startup_wait(&wt, "entered", &mut worker);
        // Signal only the worker, as the log supervisor does. Its children must not
        // inherit the lock. Keep them alive until two successors have reached setup.
        unsafe {
            libc::kill(worker.0.id() as i32, signal);
        }
        assert!(!worker.0.wait().unwrap().success());
        let a = other.worktree(&format!("next_a_{index}"));
        let b = other.worktree(&format!("next_b_{index}"));
        let mut aw = startup_worker(&other, &a, cli.state.path(), "0");
        startup_wait(&a, "entered", &mut aw);
        let mut bw = startup_worker(&other, &b, cli.state.path(), "0");
        startup_wait(&b, "entered", &mut bw);
        // Clean the setup left alive by PID-directed cancellation, before its group
        // leader can be reused. This is existing up cancellation behavior.
        unsafe {
            libc::kill(-(worker.0.id() as i32), libc::SIGKILL);
        }
    }
}

#[test]
fn startup_admission_cancellation_while_queued_never_reaches_setup() {
    let config = format!(
        "{}\n[admission]\ntimeout = \"30s\"\n",
        CONFIG.replace(
            "name = \"web\"",
            "name = \"web\"\nsetup = \"touch setup-ran\""
        )
    );
    let cli = Cli::with_config(&config);
    let wt = cli.worktree("cancel_queue");
    use std::os::unix::process::CommandExt;
    let log = std::fs::File::create(wt.join("startup-test.log")).unwrap();
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .env("GROVE_LOAD", "100")
        .args(["up", "--heavy"])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .process_group(0)
        .spawn()
        .unwrap();
    let mut child = StartupChild(child, wt.clone(), cli.state.path().to_path_buf());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(wt.join("startup-test.log")).unwrap();
        if log.contains("startup admission: waiting") {
            break;
        }
        assert!(child.0.try_wait().unwrap().is_none(), "{log}");
        assert!(std::time::Instant::now() < deadline, "{log}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // SAFETY: the logged up supervisor is the unreaped child owned by this test.
    unsafe {
        libc::kill(child.0.id() as i32, libc::SIGTERM);
    }
    assert_eq!(child.0.wait().unwrap().code(), Some(143));
    assert!(!wt.join("setup-ran").exists());
}

#[test]
fn setup_receipt_reinstalls_a_venv_after_recreating_the_identical_worktree_path() {
    let cli = Cli::with_config(VENV_SETUP_CONFIG);
    let wt = venv_worktree(&cli);
    let ignore = wt.join(".gitignore");
    let mut contents = std::fs::read_to_string(&ignore).unwrap();
    contents.push_str("backend/.venv/\nbackend/installs\n");
    std::fs::write(ignore, contents).unwrap();
    common::git(&wt, &["add", ".gitignore", "backend/install.py"]);
    common::git(&wt, &["commit", "-m", "record venv fixture"]);
    cli.run(&wt, &["up"]).success();
    cli.run(&wt, &["down"]).success();
    common::git(&cli.fx.main, &["worktree", "remove", wt.to_str().unwrap()]);
    common::git(
        &cli.fx.main,
        &["worktree", "add", wt.to_str().unwrap(), "venv_before"],
    );
    assert!(!wt.join("backend/.venv").exists());
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 1);
    let output = std::process::Command::new(wt.join("backend/.venv/bin/probe"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        wt.join("backend/.venv")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 1);
}

#[test]
fn setup_receipt_repairs_deleted_and_partial_venvs() {
    for removed in [".venv", ".venv/pyvenv.cfg", ".venv/bin/python"] {
        let cli = Cli::with_config(VENV_SETUP_CONFIG);
        let wt = venv_worktree(&cli);
        cli.run(&wt, &["up"]).success();
        let path = wt.join("backend").join(removed);
        if removed == ".venv" {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
        cli.run(&wt, &["up"]).success();
        assert_eq!(input_setup_runs(&wt), 2, "must repair {removed}");
        assert!(
            std::process::Command::new(wt.join("backend/.venv/bin/probe"))
                .status()
                .unwrap()
                .success()
        );
        cli.run(&wt, &["up"]).success();
        assert_eq!(input_setup_runs(&wt), 2);
    }
}

#[test]
fn setup_receipt_migrates_legacy_receipts_once_with_or_without_a_venv() {
    for has_venv in [true, false] {
        let plain =
            INPUT_SETUP_CONFIG.replace("setup_inputs = [\"uv.lock\", \"pyproject.toml\"]", "");
        let cli = Cli::with_config(if has_venv { VENV_SETUP_CONFIG } else { &plain });
        let wt = if has_venv {
            venv_worktree(&cli)
        } else {
            input_setup_worktree(&cli)
        };
        cli.run(&wt, &["up"]).success();
        let dir = registry_of(&cli)
            .get(&wt)
            .unwrap()
            .unwrap()
            .instance_dir
            .unwrap();
        let marker = dir.join(if has_venv {
            ".setup-backend"
        } else {
            ".setup-web"
        });
        // These are the exact pre-receipt formats, not values derived from the new writer.
        let legacy = if has_venv {
            "python3 install.py"
        } else {
            "echo installed >> installs; test ! -f fail && if test -f mutate; then echo changed >> uv.lock; fi"
        };
        std::fs::write(marker, legacy).unwrap();
        cli.run(&wt, &["up"]).success();
        assert_eq!(input_setup_runs(&wt), 2);
        cli.run(&wt, &["up"]).success();
        assert_eq!(input_setup_runs(&wt), 2);
    }
}

#[test]
fn setup_receipt_rejects_a_successful_repair_that_does_not_restore_the_expected_venv() {
    let cli = Cli::with_config(VENV_SETUP_CONFIG);
    let wt = venv_worktree(&cli);
    cli.run(&wt, &["up"]).success();
    let backend = wt.join("backend");
    let script = std::fs::read_to_string(backend.join("install.py")).unwrap();
    std::fs::remove_dir_all(backend.join(".venv")).unwrap();
    std::fs::write(backend.join("install.py"), "pass\n").unwrap();
    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    assert!(String::from_utf8_lossy(&output.stderr).contains("venv"));
    cli.run(&wt, &["up"]).failure();
    std::fs::write(backend.join("install.py"), script).unwrap();
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 2);
    assert!(
        std::process::Command::new(backend.join(".venv/bin/probe"))
            .status()
            .unwrap()
            .success()
    );
    cli.run(&wt, &["up"]).success();
    assert_eq!(input_setup_runs(&wt), 2);
}

#[test]
fn mongo_readiness_waits_for_the_seed_interpreter_before_running_seed_once() {
    use std::os::unix::fs::PermissionsExt;
    let listener = TcpListener::bind("127.0.0.1:0").expect("TCP-only listener");
    let port = listener.local_addr().unwrap().port();
    let cli = Cli::with_fake_docker(
        &resource_seed_config(
            port,
            "test -f mongo-ready && echo seeded >> seed-count && test ! -f fail-seed",
        ),
        "existing-mongo",
    );
    let wt = cli.worktree("mongo_recovery");
    std::fs::create_dir_all(wt.join(".venv/bin")).unwrap();
    let python = wt.join(".venv/bin/python");
    std::fs::write(&python, "#!/bin/sh\nexec python3 \"$@\"\n").unwrap();
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        wt.join("pymongo.py"),
        format!(
            r#"
from pathlib import Path
class errors:
    PyMongoError = OSError
class MongoClient:
    def __init__(self, uri, **kwargs):
        assert uri.startswith('mongodb://127.0.0.1:{port}/')
        assert 'directConnection=true' in uri
        self.admin = self
    def __enter__(self): return self
    def __exit__(self, *args): pass
    def command(self, name):
        assert name == 'hello'
        path = Path('probe-count')
        count = int(path.read_text()) + 1 if path.exists() else 1
        path.write_text(str(count))
        if count < 3: return {{'ok': 1, 'isWritablePrimary': False}}
        Path('mongo-ready').touch()
        return {{'ok': 1, 'isWritablePrimary': True}}
"#
        ),
    )
    .unwrap();
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(wt.join("seed-count")).unwrap(),
        "seeded\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("probe-count")).unwrap(),
        "3"
    );
    cli.run(&wt, &["up"]).success();
    assert_eq!(
        std::fs::read_to_string(wt.join("seed-count")).unwrap(),
        "seeded\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("probe-count")).unwrap(),
        "3"
    );
    std::fs::write(wt.join("fail-seed"), "").unwrap();
    cli.run(&wt, &["seed", "--force"]).failure();
    assert_eq!(
        std::fs::read_to_string(wt.join("seed-count")).unwrap(),
        "seeded\nseeded\n"
    );
}

#[test]
fn mongo_readiness_client_error_stops_before_the_seed() {
    use std::os::unix::fs::PermissionsExt;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let cli = Cli::with_fake_docker(&resource_seed_config(port, "touch seed-ran"), "mongo");
    let wt = cli.worktree("missing_client");
    std::fs::create_dir_all(wt.join(".venv/bin")).unwrap();
    let python = wt.join(".venv/bin/python");
    std::fs::write(&python, "#!/bin/sh\nexit 2\n").unwrap();
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = cli.run(&wt, &["up"]).failure().get_output().clone();
    assert!(String::from_utf8_lossy(&output.stderr).contains("PyMongo"));
    assert!(!wt.join("seed-ran").exists());
}

/// A setup-only instance that never got past startup admission used to read as a plain
/// `stopped` everywhere, so an agent took the half-made .venv for a finished one.
const SETUP_ONLY_CONFIG: &str = r#"
version = 1
[admission]
timeout = "1s"
[[service]]
name = "venv"
setup = "touch synced"
setup_inputs = ["uv.lock"]
"#;

#[test]
fn status_and_ls_say_when_up_failed_before_setup_ever_completed() {
    let cli = Cli::with_config(SETUP_ONLY_CONFIG);
    let wt = cli.worktree("admission_failed");
    std::fs::write(wt.join("uv.lock"), "lock").unwrap();
    let up = |load: &str| {
        let mut command = Command::cargo_bin("grove").expect("binary");
        command
            .current_dir(&wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
            .env("GROVE_PORT_RANGE", cli.port_range())
            .env("GROVE_LOAD", load)
            .env("GROVE_CORES", "4")
            .args(["up", "--heavy"])
            .assert()
    };
    let text = |args: &[&str]| -> String {
        String::from_utf8_lossy(&cli.run(&wt, args).success().get_output().stdout).into_owned()
    };

    up("100").failure();
    assert!(!wt.join("synced").exists());
    let status = text(&["status"]);
    assert!(
        status.contains("setup: venv never completed (last up ")
            && status.contains(": startup admission: timed out after ")
            && status.contains("up log:   "),
        "{status}"
    );
    let json: serde_json::Value = serde_json::from_str(&text(&["status", "--json"])).unwrap();
    assert_eq!(
        json["setup_incomplete"],
        serde_json::json!(["venv"]),
        "{json}"
    );
    assert_eq!(json["last_up"]["failed"], true, "{json}");
    assert_eq!(json["last_up"]["exit_code"], 1, "{json}");
    let ls = text(&["ls"]);
    let row = ls.lines().find(|l| l.contains("admission_failed")).unwrap();
    assert!(row.contains("up failed"), "{ls}");
    assert!(
        ls.contains("1 whose last up failed. `grove status NAME` says why."),
        "{ls}"
    );

    up("0").success();
    assert!(wt.join("synced").exists());
    let status = text(&["status"]);
    assert!(
        !status.contains("never completed") && !status.contains("up log:"),
        "{status}"
    );
    let ls = text(&["ls"]);
    let row = ls.lines().find(|l| l.contains("admission_failed")).unwrap();
    assert!(
        row.contains("stopped") && !ls.contains("last up failed"),
        "{ls}"
    );
}

#[test]
fn status_names_a_setup_that_has_never_run() {
    let cli = Cli::with_config(SETUP_ONLY_CONFIG);
    let wt = cli.worktree("never_up");
    let status = String::from_utf8_lossy(&cli.run(&wt, &["status"]).success().get_output().stdout)
        .into_owned();
    assert!(
        status.contains("setup: venv never completed (no grove up has run here); run grove up"),
        "{status}"
    );
}

/// Ctrl-C during `up` is the person at the keyboard, not a broken instance: say so, and
/// keep it out of the failed count `ls` asks someone to investigate.
#[test]
fn an_up_stopped_with_ctrl_c_reads_as_interrupted_not_failed() {
    let config = SETUP_ONLY_CONFIG.replace("touch synced", "touch started; sleep 3");
    let cli = Cli::with_config(&config);
    let wt = cli.worktree("ctrl_c");
    std::fs::write(wt.join("uv.lock"), "lock").unwrap();
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .arg("up")
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !wt.join("started").exists() {
        assert!(std::time::Instant::now() < deadline, "setup did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // SAFETY: child.id() is the live process this test owns.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));

    let text = |args: &[&str]| -> String {
        String::from_utf8_lossy(&cli.run(&wt, args).success().get_output().stdout).into_owned()
    };
    let status = text(&["status"]);
    assert!(
        status.contains("setup: venv never completed (last up ")
            && status.contains(": interrupted (Ctrl-C)); run grove up")
            && !status.contains("exit code 130"),
        "{status}"
    );
    let json: serde_json::Value = serde_json::from_str(&text(&["status", "--json"])).unwrap();
    assert_eq!(json["last_up"]["interrupted"], true, "{json}");
    assert_eq!(json["last_up"]["failed"], false, "{json}");
    let ls = text(&["ls"]);
    let row = ls.lines().find(|l| l.contains("ctrl_c")).unwrap();
    assert!(
        row.contains("interrupted") && !row.contains("up failed"),
        "{ls}"
    );
    assert!(!ls.contains("last up failed"), "{ls}");
}

/// A slow `up` is not a hung one. While it works, `status` must say so and what it is
/// doing, never call its setup unfinished and send someone to start a second `up`.
#[test]
fn status_during_a_running_up_says_wait_not_run_grove_up() {
    let config = SETUP_ONLY_CONFIG.replace("touch synced", "touch started; sleep 30");
    let cli = Cli::with_config(&config);
    let wt = cli.worktree("slow_up");
    std::fs::write(wt.join("uv.lock"), "lock").unwrap();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .arg("up")
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !wt.join("started").exists() {
        assert!(std::time::Instant::now() < deadline, "setup did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let text = |args: &[&str]| -> String {
        String::from_utf8_lossy(&cli.run(&wt, args).success().get_output().stdout).into_owned()
    };
    let status = text(&["status"]);
    let json: serde_json::Value = serde_json::from_str(&text(&["status", "--json"])).unwrap();
    let ls = text(&["ls"]);
    // SAFETY: child.id() is the live process this test owns.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    child.wait().unwrap();

    assert!(
        status.contains("up:       grove up still running here (since ")
            && status.contains(&format!("pid {})", child.id()))
            && status.contains("wait for it, do not start another")
            && status.contains("now:      venv: ")
            && status.contains("up log:   ")
            && !status.contains("run grove up")
            && !status.contains("never completed"),
        "{status}"
    );
    assert_eq!(json["last_up"]["running"], true, "{json}");
    assert_eq!(json["last_up"]["failed"], false, "{json}");
    let row = ls.lines().find(|l| l.contains("slow_up")).unwrap();
    assert!(row.contains("starting"), "{ls}");
}

#[test]
fn status_of_an_existing_instance_does_not_wait_for_the_registry_writer() {
    let cli = Cli::with_config(SETUP_ONLY_CONFIG);
    let wt = cli.worktree("status_lock");
    cli.run(&wt, &["status"]).success();

    let lock_path = cli.state.path().join("registry.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .unwrap();
    lock.lock().unwrap();

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .arg("status")
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("status waited for the registry writer");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    lock.unlock().unwrap();
}

/// `grove ls | head` closes the pipe before grove is done printing. That is the reader
/// saying it has enough, not an error: no panic text, no failure code.
#[test]
fn a_reader_that_closes_early_ends_reporting_commands_quietly() {
    use std::os::unix::process::ExitStatusExt;
    let cli = Cli::with_config(SETUP_ONLY_CONFIG);
    let wt = cli.worktree("closed_pipe");
    for args in [&["ls"][..], &["status"], &["--help"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
            .args(args)
            .current_dir(&wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .env("GROVE_PORT_RANGE", cli.port_range())
            .stdout(writer)
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
            "{args:?}: {stderr}"
        );
        let status = output.status;
        assert!(
            status.success() || status.signal() == Some(libc::SIGPIPE),
            "{args:?}: {status:?} {stderr}"
        );
    }
}

/// `down` while this instance's `up` is still seeding: the up must be gone before down
/// says stopped, and nothing it would have started may come up afterwards.
#[test]
fn down_stops_an_up_that_is_still_running_before_tearing_down() {
    let config = SEEDED_CONFIG.replace(
        "echo $GROVE_SLUG >> seeded.log",
        "touch seeding; sleep 6; echo $GROVE_SLUG >> seeded.log",
    );
    let cli = Cli::with_config(&config);
    let wt = cli.worktree("down_mid_up");
    let mut up = std::process::Command::new(assert_cmd::cargo::cargo_bin("grove"))
        .arg("up")
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CACHE_DIR", cli.state.path().join("store"))
        .env("PATH", cli.client_path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !wt.join("seeding").exists() {
        assert!(std::time::Instant::now() < deadline, "seed did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let down = cli.run(&wt, &["down"]).success();
    let out = String::from_utf8_lossy(&down.get_output().stdout).into_owned();
    // down has returned: the up must already be over, not merely signalled.
    let exited = up.try_wait().unwrap();
    if exited.is_none() {
        let _ = up.kill();
        let _ = up.wait();
    }
    assert!(exited.is_some(), "grove up still running after down: {out}");
    assert!(
        out.contains(&format!(
            "stopped the running grove up (pid {}) first",
            up.id()
        )) && out.contains("stopped down_mid_up"),
        "{out}"
    );

    // Past the point where the seed would have finished and the service started.
    std::thread::sleep(std::time::Duration::from_secs(8));
    assert!(!wt.join("seeded.log").exists(), "the seed kept running");
    let status = String::from_utf8_lossy(&cli.run(&wt, &["status"]).success().get_output().stdout)
        .into_owned();
    assert!(
        !status.contains("running  pid") && !status.contains("still running here"),
        "{status}"
    );

    // Idempotent: again with nothing running is a plain down.
    let again = cli.run(&wt, &["down"]).success();
    let again = String::from_utf8_lossy(&again.get_output().stdout).into_owned();
    assert!(!again.contains("grove up (pid"), "{again}");
}

fn clean_linked(cli: &Cli, name: &str, upstream: bool) -> std::path::PathBuf {
    let wt = cli.worktree(name);
    cli.run(&wt, &["status"]).success();
    if upstream {
        let remote = cli.state.path().join(format!("{name}.git"));
        common::git(&cli.fx.main, &["init", "--bare", remote.to_str().unwrap()]);
        common::git(&wt, &["remote", "add", "origin", remote.to_str().unwrap()]);
        common::git(&wt, &["push", "-u", "origin", name]);
    }
    wt
}

#[test]
fn clean_defaults_to_dry_run_and_skips_no_upstream() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "no_upstream", false);
    cli.run(&cli.fx.main, &["clean", "--min-age", "0"])
        .success()
        .stdout(predicates::str::contains("no upstream"));
    assert!(wt.exists());
    // Even an eligible tree survives the default and explicit dry run.
    common::git(&wt, &["branch", "--set-upstream-to=main"]);
    for args in [
        &["clean", "--min-age", "0"][..],
        &["clean", "--min-age", "0", "--dry-run"][..],
    ] {
        cli.run(&cli.fx.main, args)
            .success()
            .stdout(predicates::str::contains("would free"));
        assert!(wt.exists());
    }
}

/// A `gh` on PATH that fails its first `fails` calls with `stderr`, then prints one
/// GraphQL page naming `prs`. The main checkout's origin becomes acme/widgets on GitHub.
struct StubGh {
    dir: std::path::PathBuf,
}

impl StubGh {
    fn new(cli: &Cli, fails: u32, stderr: &str, prs: &[(&Path, &str)]) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = cli.state.path().to_path_buf();
        common::git(
            &cli.fx.main,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        );
        let nodes: Vec<serde_json::Value> = prs
            .iter()
            .enumerate()
            .map(|(i, (worktree, state))| {
                serde_json::json!({
                    "number": i + 1,
                    "state": state,
                    "headRefName": worktree.file_name().unwrap().to_str().unwrap(),
                    "headRefOid": common::git(worktree, &["rev-parse", "HEAD"]).trim(),
                    "isCrossRepository": false,
                    "updatedAt": "2026-12-01T00:00:00Z",
                })
            })
            .collect();
        let page = serde_json::json!({"data": {"repository": {"pullRequests": {
            "nodes": nodes,
            "pageInfo": {"hasNextPage": false, "endCursor": null},
        }}}});
        std::fs::write(dir.join("gh-page.json"), page.to_string()).unwrap();
        std::fs::write(dir.join("gh-stderr"), format!("{stderr}\n")).unwrap();
        let script = format!(
            "#!/bin/sh\nd='{}'\nn=$(( $(cat \"$d/gh-calls\" 2>/dev/null || echo 0) + 1 ))\necho $n > \"$d/gh-calls\"\nif [ $n -le {fails} ]; then cat \"$d/gh-stderr\" >&2; exit 1; fi\ncat \"$d/gh-page.json\"\n",
            dir.display()
        );
        std::fs::write(dir.join("gh"), script).unwrap();
        std::fs::set_permissions(dir.join("gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        StubGh { dir }
    }

    fn calls(&self) -> u32 {
        std::fs::read_to_string(self.dir.join("gh-calls")).map_or(0, |n| n.trim().parse().unwrap())
    }

    fn cache_home(&self) -> String {
        self.dir.join("xdg-cache").to_string_lossy().into_owned()
    }

    fn cache_file(&self) -> std::path::PathBuf {
        self.dir.join("xdg-cache/grove/prs/acme__widgets.json")
    }

    fn seed_cache(&self, age_secs: u64, prs: &[(&Path, &str)]) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let prs: Vec<serde_json::Value> = prs
            .iter()
            .enumerate()
            .map(|(i, (worktree, state))| {
                serde_json::json!({
                    "number": i + 1,
                    "state": state,
                    "headRefName": worktree.file_name().unwrap().to_str().unwrap(),
                    "headRefOid": common::git(worktree, &["rev-parse", "HEAD"]).trim(),
                    "isCrossRepository": false,
                })
            })
            .collect();
        let file = self.cache_file();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let snapshot = serde_json::json!({"fetched_at": now - age_secs, "prs": prs});
        std::fs::write(file, snapshot.to_string()).unwrap();
    }

    fn clean(&self, cli: &Cli) -> (String, String) {
        let cache = self.cache_home();
        let env = [
            ("GROVE_GH_PRS", ""),
            ("GROVE_GH_RETRY_BASE_MS", "1"),
            ("XDG_CACHE_HOME", cache.as_str()),
        ];
        let out = cli
            .run_env(&cli.fx.main, &env, &["clean", "--min-age", "0"])
            .success();
        let output = out.get_output();
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

fn line_of(out: &str, slug: &str) -> String {
    out.lines()
        .find(|l| l.contains(slug))
        .map(str::to_owned)
        .unwrap_or_default()
}

const GATEWAY_TIMEOUT: &str = "gh: HTTP 504: Gateway Timeout (https://api.github.com/graphql)";

#[test]
fn clean_retries_github_5xx_and_caches_the_pr_state_it_gets() {
    let cli = Cli::new();
    let merged = clean_linked(&cli, "merged_branch", false);
    let open = clean_linked(&cli, "open_branch", false);
    let gh = StubGh::new(
        &cli,
        2,
        GATEWAY_TIMEOUT,
        &[(&merged, "MERGED"), (&open, "OPEN")],
    );

    let (out, err) = gh.clean(&cli);
    assert_eq!(gh.calls(), 3, "{err}");
    let retries: Vec<_> = err.lines().filter(|l| l.contains("retry")).collect();
    assert_eq!(retries.len(), 2, "{err}");
    assert!(
        retries[0].starts_with(
            "grove clean: gh pr list for acme/widgets failed (HTTP 504), retry 1/3 in "
        ),
        "{err}"
    );
    assert!(retries[1].contains("retry 2/3"), "{err}");
    assert!(
        line_of(&out, "merged_branch").contains("would free"),
        "{out}"
    );
    assert!(line_of(&out, "open_branch").contains("pr #2 open"), "{out}");
    assert!(!out.contains("(cached)"), "{out}");
    assert!(out.contains("github: 2 GitHub requests retried"), "{out}");

    let cache: serde_json::Value =
        serde_json::from_slice(&std::fs::read(gh.cache_file()).expect("cache written"))
            .expect("cache is JSON");
    assert!(cache["fetched_at"].as_u64().is_some(), "{cache}");
    assert_eq!(cache["prs"].as_array().unwrap().len(), 2, "{cache}");

    // The next run asks only for what changed since and merges it into the cache.
    let (out, err) = gh.clean(&cli);
    assert_eq!(gh.calls(), 4, "{err}");
    assert!(
        line_of(&out, "merged_branch").contains("would free"),
        "{out}"
    );
    let cache: serde_json::Value =
        serde_json::from_slice(&std::fs::read(gh.cache_file()).unwrap()).unwrap();
    assert_eq!(cache["prs"].as_array().unwrap().len(), 2, "{cache}");
    assert_eq!(cache["watermark"], "2026-12-01T00:00:00Z", "{cache}");
}

#[test]
fn clean_falls_back_to_a_fresh_pr_cache_trusting_only_merged_and_closed() {
    let cli = Cli::new();
    let merged = clean_linked(&cli, "merged_branch", false);
    let open = clean_linked(&cli, "open_branch", false);
    let _missing = clean_linked(&cli, "missing_branch", false);
    let gh = StubGh::new(&cli, 99, GATEWAY_TIMEOUT, &[]);
    gh.seed_cache(3600, &[(&merged, "MERGED"), (&open, "OPEN")]);

    let (out, err) = gh.clean(&cli);
    assert_eq!(gh.calls(), 4, "{err}");
    assert!(
        err.contains(
            "grove clean: GitHub unavailable for acme/widgets (HTTP 504); using PR state cached 1h ago"
        ),
        "{err}"
    );
    assert!(
        line_of(&out, "merged_branch").contains("would free"),
        "{out}"
    );
    assert!(
        line_of(&out, "open_branch").contains("pr #2 open (cached)"),
        "{out}"
    );
    assert!(
        line_of(&out, "missing_branch").contains("no merged/closed PR (cached)"),
        "{out}"
    );
    assert!(
        out.contains("PR state for acme/widgets cached 1h ago, so only merged/closed PRs count"),
        "{out}"
    );
}

#[test]
fn clean_keeps_everything_when_github_fails_and_the_cache_is_missing_or_old() {
    let cli = Cli::new();
    let merged = clean_linked(&cli, "merged_branch", false);
    let gh = StubGh::new(&cli, 99, GATEWAY_TIMEOUT, &[]);
    for seed in [None, Some(48 * 3600)] {
        if let Some(age) = seed {
            gh.seed_cache(age, &[(&merged, "MERGED")]);
        }
        let (out, err) = gh.clean(&cli);
        assert!(
            line_of(&out, "merged_branch").contains("pr state unknown (gh failed: HTTP 504)"),
            "{out}"
        );
        assert_eq!(err.matches("retry").count(), 3, "{err}");
        assert!(!err.contains("using PR state cached"), "{err}");
    }
}

#[test]
fn clean_does_not_retry_a_gh_authentication_failure() {
    let cli = Cli::new();
    let merged = clean_linked(&cli, "merged_branch", false);
    let gh = StubGh::new(
        &cli,
        99,
        "HTTP 401: Bad credentials (https://api.github.com/graphql)",
        &[],
    );
    gh.seed_cache(60, &[(&merged, "MERGED")]);
    let (out, err) = gh.clean(&cli);
    assert_eq!(gh.calls(), 1, "{err}");
    assert!(!err.contains("retry"), "{err}");
    assert!(
        line_of(&out, "merged_branch").contains("pr state unknown (gh authentication failed)"),
        "{out}"
    );
}

#[test]
fn clean_yes_removes_worktree_and_releases_registry() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "idle_clean", true);
    cli.run(&cli.fx.main, &["clean", "--min-age", "0", "--yes"])
        .success()
        .stdout(predicates::str::contains("removed, freed"));
    assert!(!wt.exists());
    assert!(
        !common::git(&cli.fx.main, &["worktree", "list", "--porcelain"])
            .contains(wt.to_str().unwrap())
    );
    let registry = grove::registry::Registry::at(cli.state.path().join("registry.json"));
    assert!(registry.get(&wt).unwrap().is_none());
    assert!(registry.get(&cli.fx.main).unwrap().is_none());
}

#[test]
fn clean_skips_dirty_worktrees() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "dirty_clean", true);
    std::fs::write(wt.join("uncommitted"), "keep me").unwrap();
    for args in [
        &["clean", "--min-age", "0"][..],
        &["clean", "--min-age", "0", "--yes"][..],
    ] {
        cli.run(&cli.fx.main, args)
            .success()
            .stdout(predicates::str::contains("uncommitted changes"));
        assert!(wt.exists());
    }
}

// A separate test process supplies GROVE_STATE_DIR without mutating the parallel suite's env.
#[test]
fn clean_lock_holder() {
    let Some(wt) = std::env::var_os("GROVE_CLEAN_LOCK_TREE") else {
        return;
    };
    let _lock = grove::instance::lock_up(Path::new(&wt)).unwrap();
    println!("locked");
    use std::io::Write;
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
}

#[test]
fn clean_skips_locked_worktree() {
    use std::io::{BufRead, Write};
    use std::process::Stdio;
    let cli = Cli::new();
    let wt = clean_linked(&cli, "locked_clean", false);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "clean_lock_holder", "--nocapture"])
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_CLEAN_LOCK_TREE", &wt)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    loop {
        if lines
            .next()
            .expect("lock holder exited")
            .unwrap()
            .ends_with("locked")
        {
            break;
        }
    }
    let output = cli.run(&cli.fx.main, &["clean", "--min-age", "0"]);
    child.stdin.take().unwrap().write_all(b"done\n").unwrap();
    assert!(child.wait().unwrap().success());
    output
        .success()
        .stdout(predicates::str::contains("instance lock"));
    assert!(wt.exists());
}

#[test]
fn clean_skips_open_files() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "open_clean", false);
    let _file = std::fs::File::open(wt.join("README.md")).unwrap();
    cli.run(&cli.fx.main, &["clean", "--min-age", "0", "--yes"])
        .success()
        .stdout(predicates::str::contains("open files (pid"));
    assert!(wt.exists());
}

#[test]
fn clean_freed_bytes_exclude_hardlinks() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "bytes_clean", true);
    let deps = wt.join("node_modules");
    std::fs::create_dir(&deps).unwrap();
    std::fs::write(deps.join("private"), vec![1u8; 1024 * 1024]).unwrap();
    let shared = cli.state.path().join("shared");
    std::fs::write(&shared, vec![2u8; 1024 * 1024]).unwrap();
    std::fs::hard_link(&shared, deps.join("shared")).unwrap();
    let bytes = grove::footprint::unique_reclaimable(&wt);
    assert!((1024 * 1024..1200 * 1024).contains(&bytes), "{bytes}");
    let size = grove::footprint::human_size(bytes);
    cli.run(&cli.fx.main, &["clean", "--min-age", "0"])
        .success()
        .stdout(predicates::str::contains(format!("would free {size}")));
    cli.run(&cli.fx.main, &["clean", "--min-age", "0", "--yes"])
        .success()
        .stdout(predicates::str::contains(format!("removed, freed {size}")));
    assert!(!wt.exists());
    assert!(shared.exists());
}

#[test]
#[cfg(not(target_os = "linux"))]
fn clean_refuses_when_lsof_is_missing() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "missing_lsof", true);
    let bin = cli.state.path().join("only-git");
    std::fs::create_dir(&bin).unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
    Command::cargo_bin("grove")
        .unwrap()
        .current_dir(&cli.fx.main)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("PATH", &bin)
        .args(["clean", "--min-age", "0", "--yes"])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "lsof not found; refusing to delete",
        ));
    assert!(wt.exists());
}

#[test]
fn clean_skips_running_stack() {
    let cli = Cli::new();
    let wt = cli.worktree("running_clean");
    cli.run(&wt, &["up"]).success();
    cli.run(&cli.fx.main, &["clean", "--min-age", "0", "--yes"])
        .success()
        .stdout(predicates::str::contains("running stack"));
    assert!(wt.exists());
}

#[test]
fn clean_unknown_selector_reclaims_nothing() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "selected_clean", true);
    cli.run(
        &cli.fx.main,
        &[
            "clean",
            "--min-age",
            "0",
            "selected_clean",
            "unknown",
            "--yes",
        ],
    )
    .failure()
    .stderr(predicates::str::contains("no instance named"));
    assert!(wt.exists());
}

#[test]
fn clean_never_removes_primary_or_unlinked_worktree() {
    let cli = Cli::new();
    cli.run(&cli.fx.main, &["status"]).success();
    let unlinked = cli.fx.add_worktree("unlinked_clean");
    cli.run(&cli.fx.main, &["clean", "--min-age", "0", "--yes"])
        .success()
        .stdout(predicates::str::contains("primary worktree"));
    assert!(cli.fx.main.exists());
    assert!(unlinked.exists());
}

#[test]
fn clean_skips_unpushed_commits() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "unpushed_clean", true);
    std::fs::write(wt.join("README.md"), "not pushed\n").unwrap();
    common::git(&wt, &["add", "README.md"]);
    common::git(&wt, &["commit", "-m", "local commit"]);
    cli.run(&cli.fx.main, &["clean", "--min-age", "0", "--yes"])
        .success()
        .stdout(predicates::str::contains("unpushed commits"));
    assert!(wt.exists());
}

#[test]
fn clean_yes_conflicts_with_explicit_dry_run() {
    let cli = Cli::new();
    let wt = clean_linked(&cli, "conflicting_clean", false);
    cli.run(
        &cli.fx.main,
        &["clean", "--min-age", "0", "--yes", "--dry-run"],
    )
    .failure();
    assert!(wt.exists());
}

#[test]
fn setup_only_preserves_idle_sibling() {
    let config = CONFIG.replace("[ports]", "[idle]\nstop_after = \"1h\"\n\n[ports]");
    let cli = Cli::with_config(&config);
    let stale = cli.worktree("idle_sibling");
    let fresh = cli.worktree("setup_dependencies");
    cli.run(&stale, &["up"]).success();
    backdate(&cli, &stale, 3 * 3600);
    for args in [
        vec!["up", "--setup-only", "--dry-run"],
        vec!["up", "--setup-only"],
    ] {
        cli.run(&fresh, &args).success();
        assert!(registry_of(&cli).get(&stale).unwrap().unwrap().is_running());
    }
    cli.run(&fresh, &["up"]).success();
    assert!(!registry_of(&cli).get(&stale).unwrap().unwrap().is_running());
    cli.run(&fresh, &["down"]).success();
}

#[test]
fn run_bounds_wait_for_a_child_ignoring_term() {
    let cli = Cli::new();
    let wt = cli.worktree("ignore_term");
    let log = std::fs::File::create(wt.join("stderr")).unwrap();
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("grove"))
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .args([
            "run",
            "--",
            "python3",
            "-c",
            r#"
import os, pathlib, signal, subprocess, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
descendant = subprocess.Popen(["sleep", "60"])
pathlib.Path("descendant").write_text(str(descendant.pid))
pathlib.Path("ready").write_text(str(os.getpid()))
time.sleep(60)
"#,
        ])
        .stdin(std::process::Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    let began = std::time::Instant::now();
    while !wt.join("ready").exists() {
        assert!(began.elapsed().as_secs() < 15);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let pid: i32 = std::fs::read_to_string(wt.join("ready"))
        .unwrap()
        .parse()
        .unwrap();
    let sent = std::time::Instant::now();
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if sent.elapsed().as_secs() >= 6 {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let descendant: i32 = std::fs::read_to_string(wt.join("descendant"))
        .unwrap()
        .parse()
        .unwrap();
    let descendant_survived = process_is_running(descendant);
    if descendant_survived {
        unsafe {
            libc::kill(descendant, libc::SIGKILL);
        }
    }
    assert!(
        !descendant_survived,
        "TERM-ignoring descendant survived grove"
    );
    let survived = unsafe { libc::kill(pid, 0) == 0 };
    if survived {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    assert!(!survived, "TERM-ignoring child survived grove");
    if status.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert_eq!(status.unwrap().code(), Some(143));
    assert!(sent.elapsed() >= std::time::Duration::from_secs(4));
    assert!(sent.elapsed() < std::time::Duration::from_secs(5));
    let stderr = std::fs::read_to_string(wt.join("stderr")).unwrap();
    assert!(
        stderr.contains("forwarded to child (exit killed after 4s)"),
        "{stderr}"
    );
}

#[test]
fn run_cancels_shell_and_sleep_on_pid_only_term_and_hup() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let cli = Cli::new();
        let wt = cli.worktree("shell_signal");
        let log = std::fs::File::create(wt.join("stderr")).unwrap();
        let mut grove = std::process::Command::new(assert_cmd::cargo::cargo_bin!("grove"))
            .current_dir(&wt)
            .env("GROVE_STATE_DIR", cli.state.path())
            .env("GROVE_PORT_RANGE", cli.port_range())
            .env("GROVE_LOAD", "0")
            .args(["run", "--heavy", "--", "sh", "-c",
                "trap 'echo child-got-term >&2; exit 143' TERM HUP; echo $$ > shell-pid; sh -c 'echo $$ > sleep-pid; touch ready; exec sleep 60'"])
            .stdin(std::process::Stdio::null())
            .stderr(log).spawn().unwrap();
        let began = std::time::Instant::now();
        while !wt.join("ready").exists() {
            assert!(began.elapsed().as_secs() < 15);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let shell: i32 = std::fs::read_to_string(wt.join("shell-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let sleep: i32 = std::fs::read_to_string(wt.join("sleep-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        unsafe {
            libc::kill(grove.id() as i32, signal);
        }
        let sent = std::time::Instant::now();
        let status = loop {
            if let Some(status) = grove.try_wait().unwrap() {
                break status;
            }
            if sent.elapsed().as_secs() >= 6 {
                unsafe {
                    libc::kill(shell, libc::SIGKILL);
                    libc::kill(sleep, libc::SIGKILL);
                }
                grove.kill().unwrap();
                grove.wait().unwrap();
                panic!("grove exceeded cancellation deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let stderr = std::fs::read_to_string(wt.join("stderr")).unwrap();
        let shell_alive = process_is_running(shell);
        let sleep_alive = process_is_running(sleep);
        if shell_alive || sleep_alive {
            unsafe {
                libc::kill(shell, libc::SIGKILL);
                libc::kill(sleep, libc::SIGKILL);
            }
        }
        assert!(
            !shell_alive && !sleep_alive,
            "shell/sleep survived grove: {stderr}"
        );
        assert_eq!(status.code(), Some(128 + signal), "{stderr}");
        assert!(stderr.contains("child-got-term"), "{stderr}");
    }
}

fn process_is_running(pid: i32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    output.status.success() && !output.stdout.is_empty() && !output.stdout.starts_with(b"Z")
}

#[test]
fn run_keeps_terminal_input_ctrl_c_and_restores_foreground_group() {
    let cli = Cli::new();
    let wt = cli.worktree("terminal");
    let output = std::process::Command::new("python3")
        .current_dir(&wt)
        .env("GROVE_STATE_DIR", cli.state.path())
        .env("GROVE_PORT_RANGE", cli.port_range())
        .args([
            "-c",
            r#"
import os, pty, select, signal, subprocess, sys, time
pid, fd = pty.fork()
if pid == 0:
    payload = """
import os, signal, sys, time
assert os.tcgetpgrp(0) == os.getpgrp()
signal.signal(signal.SIGINT, lambda *_: sys.exit(130))
print("tty-ready", flush=True)
assert input() == "hello"
print("input-received", flush=True)
while True: time.sleep(0.05)
"""
    result = subprocess.run([sys.argv[1], "run", "--", "python3", "-c", payload])
    assert result.returncode == 130, result.returncode
    assert os.tcgetpgrp(0) == os.getpgrp(), "terminal not restored"
    print("terminal-restored", flush=True)
    os._exit(0)
data = b""
typed = interrupted = False
deadline = time.monotonic() + 15
try:
    while time.monotonic() < deadline:
        if select.select([fd], [], [], 0.1)[0]:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                break
            if not chunk: break
            data += chunk
        if b"tty-ready" in data and not typed:
            os.write(fd, b"hello\n")
            typed = True
        if b"input-received" in data and not interrupted:
            os.write(fd, b"\x03")
            interrupted = True
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            assert os.waitstatus_to_exitcode(status) == 0, data
            pid = 0
            break
    assert b"terminal-restored" in data, data
finally:
    if pid:
        try:
            done, status = os.waitpid(pid, os.WNOHANG)
            if not done:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
        except ChildProcessError:
            pass
    os.close(fd)
"#,
            assert_cmd::cargo::cargo_bin!("grove").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn run_names_the_missing_executable_in_plain_and_heavy_mode() {
    let cli = Cli::with_config("version = 1\n");
    for args in [
        vec!["run", "--", "does/not/exist"],
        vec!["run", "--heavy", "--", "does/not/exist"],
    ] {
        cli.run(&cli.fx.main, &args)
            .failure()
            .stderr(predicates::str::contains(format!(
                "grove run: `does/not/exist` not found (looked in {})",
                cli.fx.main.join("does/not/exist").display()
            )));
    }
}

#[test]
fn uncovered_lockfile_warns_in_doctor_and_setup_dry_run() {
    let cli = Cli::with_config("version = 1\n");
    let wt = cli.worktree("uncovered");
    std::fs::write(
        wt.join("package.json"),
        r#"{"devDependencies":{"lefthook":"1"}}"#,
    )
    .unwrap();
    std::fs::write(wt.join("pnpm-lock.yaml"), "lock").unwrap();
    std::fs::write(wt.join("pnpm-workspace.yaml"), "packages: []").unwrap();
    let output = cli.run(&wt, &["doctor"]).get_output().clone();
    let terminal = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        terminal.contains("./package.json + pnpm-lock.yaml is not installed by any service"),
        "{terminal}"
    );
    assert!(
        terminal.contains("corepack pnpm install --frozen-lockfile"),
        "{terminal}"
    );
    assert!(
        terminal.contains(r#"key = ["pnpm-lock.yaml", "pnpm-workspace.yaml"]"#),
        "{terminal}"
    );
    let output = cli
        .run(&wt, &["up", "--setup-only", "--dry-run"])
        .success()
        .get_output()
        .clone();
    let terminal = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        terminal.matches("./package.json + pnpm-lock.yaml").count(),
        1,
        "{terminal}"
    );
    assert!(terminal.contains("grove doctor"), "{terminal}");
    assert!(!terminal.contains("[[service]]"), "{terminal}");
}

#[test]
fn root_and_frontend_setup_only_caches_store_and_link_separately() {
    let cli = Cli::with_config(
        r#"
version = 1
[[service]]
name = "root"
cwd = "."
setup = "mkdir -p node_modules/.bin; echo root > node_modules/.bin/lefthook"
cache = { path = "node_modules", key = ["package-lock.json"] }
[[service]]
name = "frontend"
cwd = "frontend"
setup = "mkdir -p node_modules/.bin; echo frontend > node_modules/.bin/vite"
cache = { path = "node_modules", key = ["package-lock.json"] }
"#,
    );
    for slug in ["root_cache_first", "root_cache_second"] {
        let wt = cli.worktree(slug);
        std::fs::create_dir_all(wt.join("frontend")).unwrap();
        for cwd in [wt.clone(), wt.join("frontend")] {
            std::fs::write(cwd.join("package-lock.json"), "{}").unwrap();
        }
        let output = cli
            .run(&wt, &["up", "--setup-only"])
            .success()
            .get_output()
            .clone();
        let terminal = String::from_utf8_lossy(&output.stderr);
        if slug.ends_with("second") {
            assert_eq!(terminal.matches("cache hit").count(), 2, "{terminal}");
        }
        assert_eq!(
            std::fs::read_to_string(wt.join("node_modules/.bin/lefthook")).unwrap(),
            "root\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("frontend/node_modules/.bin/vite")).unwrap(),
            "frontend\n"
        );
        let entry = registry_of(&cli).get(&wt).unwrap().unwrap();
        assert_ne!(entry.cache_keys["root"], entry.cache_keys["frontend"]);
    }
}

#[test]
fn clean_repo_discovers_unregistered_and_protects_git_locks() {
    let cli = Cli::new();
    let wt = cli.fx.add_worktree("unregistered_clean");
    common::git(&wt, &["branch", "--set-upstream-to=main"]);
    common::git(&cli.fx.main, &["worktree", "lock", wt.to_str().unwrap()]);
    cli.run(
        &cli.fx.main,
        &[
            "clean",
            "--min-age",
            "0",
            "--repo",
            cli.fx.main.to_str().unwrap(),
            "--apply",
        ],
    )
    .success()
    .stdout(predicates::str::contains("locked worktree"));
    assert!(wt.exists());
    common::git(&cli.fx.main, &["worktree", "unlock", wt.to_str().unwrap()]);
    std::fs::write(wt.join("README.md"), "dirty").unwrap();
    cli.run(
        &cli.fx.main,
        &[
            "clean",
            "--min-age",
            "0",
            "--repo",
            cli.fx.main.to_str().unwrap(),
            "--apply",
        ],
    )
    .success()
    .stdout(predicates::str::contains("uncommitted changes"));
    assert!(wt.exists());
    common::git(&wt, &["checkout", "--", "README.md"]);
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&wt)
        .spawn()
        .unwrap();
    let result = cli.run(
        &cli.fx.main,
        &[
            "clean",
            "--min-age",
            "0",
            "--repo",
            cli.fx.main.to_str().unwrap(),
            "--apply",
        ],
    );
    child.kill().unwrap();
    child.wait().unwrap();
    result
        .success()
        .stdout(predicates::str::contains("open files (pid"));
    assert!(wt.exists());
    cli.run(
        &cli.fx.main,
        &[
            "clean",
            "--min-age",
            "0",
            "--repo",
            cli.fx.main.to_str().unwrap(),
        ],
    )
    .success()
    .stdout(predicates::str::contains("would free"));
    assert!(wt.exists());
    cli.run(
        &cli.fx.main,
        &[
            "clean",
            "--min-age",
            "0",
            "--repo",
            cli.fx.main.to_str().unwrap(),
            "--apply",
        ],
    )
    .success()
    .stdout(predicates::str::contains("removed, freed"));
    assert!(!wt.exists());
}

#[test]
fn clean_default_age_protects_queued_registered_and_unregistered_worktrees() {
    let cli = Cli::new();
    let registered = clean_linked(&cli, "queued_registered", true);
    let unregistered = cli.fx.add_worktree("queued_unregistered");
    common::git(&unregistered, &["branch", "--set-upstream-to=main"]);
    for args in [
        vec!["clean"],
        vec!["clean", "--yes"],
        vec!["clean", "--min-age", "1d", "--yes"],
    ] {
        cli.run(&cli.fx.main, &args)
            .success()
            .stdout(predicates::str::contains("active in the last"));
        assert!(registered.exists());
        assert!(unregistered.exists());
    }
    cli.run(&cli.fx.main, &["clean", "--min-age", "0", "--yes"])
        .success();
    assert!(!registered.exists());
    assert!(!unregistered.exists());
}

#[test]
fn clean_removes_an_old_unregistered_worktree_with_default_age_guard() {
    let cli = Cli::new();
    let tree = cli.fx.add_worktree("old_unregistered");
    let commit = std::process::Command::new("git")
        .current_dir(&tree)
        .args(["commit", "--allow-empty", "--amend", "--no-edit"])
        .env("GIT_COMMITTER_DATE", "1600000000 +0000")
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    common::git(&tree, &["branch", "old_base", "HEAD"]);
    common::git(&tree, &["branch", "--set-upstream-to=old_base"]);
    common::git(&tree, &["reflog", "expire", "--expire=all", "HEAD"]);
    let admin = common::git(&tree, &["rev-parse", "--absolute-git-dir"]);
    let admin = std::path::PathBuf::from(admin.trim());
    for path in [tree.clone(), tree.join(".git"), admin.join("index")] {
        std::fs::File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
            ))
            .unwrap();
    }
    cli.run(
        &cli.fx.main,
        &["clean", "--repo", cli.fx.main.to_str().unwrap(), "--yes"],
    )
    .success()
    .stdout(predicates::str::contains("removed, freed"));
    assert!(!tree.exists());
}

#[test]
fn help_lists_top_as_machine_wide() {
    let out = Command::cargo_bin("grove")
        .expect("binary")
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8_lossy(&out);
    assert!(stdout.contains("`ls`, `top`, `health`"), "{stdout}");
    assert!(stdout.contains("top "), "{stdout}");
}

/// `top` reads the registry it is pointed at and the `ps` listing it is handed, and
/// changes neither.
#[test]
fn top_json_attributes_a_fixture_listing_without_writing_the_registry() {
    let state = TempDir::new().expect("tempdir");
    let worktree = state.path().join("wt/busy");
    let registry = serde_json::json!({
        "instances": {
            worktree.to_str().unwrap(): {
                "worktree": worktree,
                "slug": "busy",
                "ports": {"backend": 41000},
                "services": {"backend": {"pid": 100, "started_at": grove::registry::now() - 120}},
                "last_used": grove::registry::now() - 600,
                "started_by": "herdr pane 3"
            },
            "/nowhere/stopped": {
                "worktree": "/nowhere/stopped",
                "slug": "stopped",
                "ports": {},
                "services": {},
                "last_used": 1
            }
        }
    });
    let text = serde_json::to_string_pretty(&registry).unwrap();
    std::fs::write(state.path().join("registry.json"), &text).unwrap();
    let wt = worktree.display();
    let fixture = state.path().join("ps.txt");
    std::fs::write(
        &fixture,
        format!(
            "  100     1   100 12.0 100000 sh -c uvicorn\n  101   100   100 30.0 200000 python -m uvicorn\n  \
             400     1   400 80.0 400000 node {wt}/node_modules/vitest/vitest.mjs\n  \
             900     1   900 200.0 900000 /opt/google/chrome/chrome\n  \
             901   900   900 50.0 100000 /opt/google/chrome/chrome --type=renderer\n  \
             950     1   950 1.0 600000 claude\n"
        ),
    )
    .unwrap();

    let out = Command::cargo_bin("grove")
        .expect("binary")
        .env("GROVE_STATE_DIR", state.path())
        .env("GROVE_PS_FIXTURE", &fixture)
        .env("GROVE_LOAD", "30.5")
        .env("GROVE_CORES", "18")
        .args(["top", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&out).expect("json");

    assert_eq!(parsed["load"], 30.5);
    assert_eq!(parsed["cores"], 18);
    let instances = parsed["instances"].as_array().expect("instances");
    assert_eq!(instances.len(), 1, "running only: {parsed}");
    let busy = &instances[0];
    assert_eq!(busy["slug"], "busy");
    assert_eq!(busy["cpu"], 122.0);
    assert_eq!(busy["services"][0]["name"], "backend");
    assert_eq!(busy["services"][0]["cpu"], 42.0);
    assert_eq!(busy["tests"]["cpu"], 80.0);
    assert_eq!(busy["started_by"], "herdr pane 3");
    let outside: Vec<&str> = parsed["outside_worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(outside, ["chrome", "claude"], "{parsed}");
    assert_eq!(parsed["outside_worktrees"][0]["cpu"], 250.0);

    let table = Command::cargo_bin("grove")
        .expect("binary")
        .env("GROVE_STATE_DIR", state.path())
        .env("GROVE_PS_FIXTURE", &fixture)
        .env("GROVE_LOAD", "30.5")
        .env("GROVE_CORES", "18")
        .arg("top")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let table = String::from_utf8_lossy(&table);
    assert!(table.contains("backend 42%"), "{table}");
    assert!(table.contains("10m ago"), "last grove command: {table}");
    assert!(
        table.contains("load 30.5 on 18 cores; outside worktrees: chrome 250%"),
        "{table}"
    );
    assert_eq!(
        std::fs::read_to_string(state.path().join("registry.json")).unwrap(),
        text,
        "top is read-only"
    );
}

/// A stack whose last grove command was hours ago but which has vitest running in its
/// worktree is in use: `ls` says so, and neither `down --idle` nor the sweep stops it.
#[test]
fn tests_running_in_a_worktree_keep_its_instance_from_counting_as_idle() {
    let cli = Cli::new();
    let here = cli.worktree("where_i_am_working");
    let testing = cli.worktree("running_vitest");
    cli.run(&here, &["up"]).success();
    cli.run(&testing, &["up"]).success();
    backdate(&cli, &testing, 3 * 3600);

    // A real process whose argv names the worktree, as a vitest worker's does.
    let bin = testing.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    let sleep = ["/bin/sleep", "/usr/bin/sleep"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .expect("sleep");
    std::fs::copy(sleep, bin.join("vitest")).unwrap();
    let mut vitest = std::process::Command::new(bin.join("vitest"))
        .arg("60")
        .spawn()
        .expect("spawn vitest stand-in");

    let out = cli
        .run(&here, &["down", "--idle", "2h", "--dry-run"])
        .success();
    let swept = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    let out = cli.run(&here, &["ls"]).success();
    let listed = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    let row = listed
        .lines()
        .find(|l| l.starts_with("running_vitest"))
        .unwrap_or_default()
        .to_string();

    let _ = vitest.kill();
    let _ = vitest.wait();

    assert!(
        !swept.contains("running_vitest"),
        "tests are running there: {swept}"
    );
    assert!(row.contains("active"), "{listed}");

    // Only the stand-in was protecting it.
    let out = cli
        .run(&here, &["down", "--idle", "2h", "--dry-run"])
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(stdout.contains("would stop running_vitest"), "{stdout}");

    cli.run(&here, &["down"]).success();
    cli.run(&testing, &["down"]).success();
}
