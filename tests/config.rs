use grove::{config, llm};
use tempfile::TempDir;

fn worktree_with(toml: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join(".grove.toml"), toml).expect("write .grove.toml");
    dir
}

#[test]
fn loads_services_from_the_worktree_root() {
    let wt = worktree_with(
        r#"
version = 1

[ports]
names = ["backend"]

[[service]]
name = "backend"
cwd = "backend"
command = "uv run uvicorn src.main:app --reload --port {{ port.backend }}"
"#,
    );

    let c = config::load(wt.path()).expect("load");

    assert_eq!(c.services.len(), 1);
    assert_eq!(c.services[0].name, "backend");
}

#[test]
fn missing_config_routes_the_agent_to_the_schema() {
    let dir = TempDir::new().expect("tempdir");

    let err = config::load(dir.path()).expect_err("must fail with no .grove.toml");

    let msg = format!("{err:#}");
    assert!(msg.contains(".grove.toml"), "should name the file: {msg}");
    assert!(
        msg.contains("grove --llm"),
        "should point at the schema so an agent can author one: {msg}"
    );
    assert!(
        msg.contains("main checkout") && !msg.contains("commit it"),
        "an untracked copy in the main checkout serves every worktree: {msg}"
    );
}

#[test]
fn a_readiness_probe_without_a_command_is_rejected() {
    let err = config::parse(
        "version = 1\n[[service]]\nname = \"venv\"\nsetup = \"uv sync\"\n\
         ready.http = \"http://localhost:1/\"\nready.timeout = \"5s\"\n",
    )
    .expect_err("nothing would ever answer");
    assert!(
        format!("{err:#}").contains("ready needs a command"),
        "{err:#}"
    );
}

/// `grove --llm` hands this example to agents to copy. If it stops parsing, every agent
/// that follows the docs writes a config grove rejects.
#[test]
fn the_documented_example_parses() {
    let c = config::parse(llm::EXAMPLE).expect("the --llm example must parse");

    let names: Vec<_> = c.services.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["backend", "frontend"]);

    assert_eq!(c.ports.names, ["frontend", "backend"]);
    assert_eq!(c.secrets.len(), 2, "backend and frontend .env.local");
    assert_eq!(c.resources.len(), 1, "the shared mongo");
}

#[test]
fn llm_reference_explains_the_container_limit_and_existing_container_boundary() {
    let reference = llm::reference();

    assert!(reference.contains("nofile=262144:262144"), "{reference}");
    assert!(reference.contains("after the image"), "{reference}");
    assert!(reference.contains("preserve"), "{reference}");
    assert!(reference.contains("recreate"), "{reference}");
    assert!(reference.contains("dotenv"), "{reference}");
    assert!(reference.contains("disable dotenv loading"), "{reference}");
    assert!(reference.contains("process variables"), "{reference}");
    assert!(reference.contains("container incarnation"), "{reference}");
}

#[test]
fn llm_reference_routes_test_switches_and_browser_failures_to_their_owners() {
    let reference = llm::reference();

    assert!(
        reference.contains("repository-specific test switch"),
        "{reference}"
    );
    assert!(reference.contains("[secrets.set]"), "{reference}");
    assert!(reference.contains("grove run"), "{reference}");
    assert!(reference.contains("grove status"), "{reference}");
    assert!(reference.contains("CDP"), "{reference}");
    assert!(
        reference.contains("agent-browser doctor --fix"),
        "{reference}"
    );
}

#[test]
fn llm_reference_explains_opt_in_network_exposure() {
    let reference = llm::reference();

    for required in [
        "grove up --expose",
        "grove up --expose-host",
        "{{ host.public }}",
        "{{ host.bind }}",
        "plain `grove up`",
        "CORS",
        "all interfaces",
        "authentication bypass",
    ] {
        assert!(
            reference.contains(required),
            "the agent reference must explain {required:?}"
        );
    }

    assert!(
        llm::EXAMPLE.contains("http://{{ host.public }}:{{ port.backend }}"),
        "the browser-facing API URL must opt in to the public host"
    );
    assert!(
        llm::EXAMPLE.contains("--host {{ host.bind }}"),
        "the service must opt in to binding all interfaces"
    );
    assert!(
        llm::EXAMPLE.contains("CORS_ORIGINS = \"http://{{ host.public }}:{{ port.frontend }}\""),
        "the allowlist must opt in to the browser-visible origin"
    );
}

#[test]
fn secrets_carry_the_per_instance_overrides() {
    let c = config::parse(llm::EXAMPLE).expect("parse");
    let backend = c
        .secrets
        .iter()
        .find(|s| s.from == "backend/.env.local")
        .expect("backend secrets block");

    // Both frontend->backend pointers and the CORS origin are the rewrites that make
    // instances independent; losing any one silently crosses two instances.
    assert!(backend.set.contains_key("CORS_ORIGINS"));
    assert!(backend.set.contains_key("MONGODB_DATABASE"));

    let frontend = c
        .secrets
        .iter()
        .find(|s| s.from == "frontend/.env.local")
        .expect("frontend secrets block");
    assert!(frontend.set.contains_key("VITE_API_URL"));
    assert!(frontend.set.contains_key("VITE_PROXY_TARGET"));
}

/// Port names reach two places that constrain them: `{{ port.<name> }}` in a template,
/// where minijinja would read a hyphen as subtraction, and `GROVE_PORT_<NAME>`, which
/// must be a legal environment variable. Both are silent corruptions, so refuse early.
#[test]
fn a_port_name_that_would_break_templates_is_refused() {
    let err = config::parse(
        r#"
version = 1
[ports]
names = ["my-port"]
"#,
    )
    .expect_err("must refuse a hyphenated port name");

    let msg = format!("{err:#}");
    assert!(msg.contains("my-port"), "should name the offender: {msg}");
}

#[test]
fn seeds_declare_a_command_and_an_optional_guard() {
    let c = config::parse(
        r#"
version = 1

[[seed]]
name = "org"
cwd = "backend"
command = "uv run python -m tests.e2e_harness.seed"

[[seed]]
name = "propositions"
cwd = "backend"
if_exists = "fixtures/propositions.archive"
command = "mongorestore --db {{ db.name }} fixtures/propositions.archive"
"#,
    )
    .expect("parse");

    assert_eq!(c.seeds.len(), 2);
    assert_eq!(c.seeds[0].name, "org");
    assert!(c.seeds[0].if_exists.is_none());
    assert_eq!(
        c.seeds[1].if_exists.as_deref(),
        Some("fixtures/propositions.archive")
    );
}

#[test]
fn seed_timeouts_default_to_twenty_minutes_and_accept_duration_units() {
    for (setting, expected) in [
        ("", "20m"),
        ("timeout = '1s'", "1s"),
        ("timeout = '25m'", "25m"),
    ] {
        let config = config::parse(&format!(
            "version = 1\n[[seed]]\nname = 'demo'\ncommand = 'true'\n{setting}\n"
        ))
        .unwrap();
        assert_eq!(config.seeds[0].timeout, expected);
    }
}

#[test]
fn seed_timeouts_must_be_positive_durations() {
    for timeout in ["0s", "-1s", "forever", "18446744073709551615h"] {
        let error = config::parse(&format!(
            "version = 1\n[[seed]]\nname = 'demo'\ncommand = 'true'\ntimeout = '{timeout}'\n"
        ))
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("seed demo: timeout"),
            "{error:#}"
        );
    }
}

#[test]
fn a_service_can_declare_what_its_setup_produces_and_what_decides_it() {
    let wt = worktree_with(
        r#"
version = 1

[ports]
names = ["web"]

[[service]]
name = "frontend"
cwd = "frontend"
setup = "npm ci"
command = "npm run dev -- --port {{ port.web }}"

[service.cache]
path = "node_modules"
key = ["package-lock.json", ".nvmrc"]
"#,
    );

    let c = config::load(wt.path()).expect("load");
    let cache = c.services[0].cache.as_ref().expect("cache declared");
    assert_eq!(cache.path, "node_modules");
    assert_eq!(cache.key, vec!["package-lock.json", ".nvmrc"]);
}

/// A cache memoizes `setup`; without one there is nothing to memoize, and a silent
/// no-op would leave the author believing worktrees share what they do not.
#[test]
fn a_cache_without_a_setup_is_refused() {
    let wt = worktree_with(
        r#"
version = 1

[ports]
names = ["web"]

[[service]]
name = "frontend"
command = "npm run dev"

[service.cache]
path = "node_modules"
key = ["package-lock.json"]
"#,
    );

    let err = config::load(wt.path()).expect_err("must refuse");
    let msg = format!("{err:#}");
    assert!(msg.contains("cache") && msg.contains("setup"), "{msg}");
}

#[test]
fn a_repo_can_declare_how_long_an_untouched_instance_may_run() {
    let wt = worktree_with(
        r#"
version = 1

[ports]
names = ["web"]

[idle]
stop_after = "90m"

[[service]]
name = "web"
command = "python3 -m http.server {{ port.web }}"
"#,
    );
    let c = config::load(wt.path()).expect("load");
    assert_eq!(c.idle.as_ref().map(|i| i.stop_after.as_str()), Some("90m"));
}

fn idle_config(idle: &str) -> config::Config {
    let wt = worktree_with(&format!(
        "version = 1\n\n[ports]\nnames = [\"web\"]\n\n{idle}\n[[service]]\nname = \"web\"\ncommand = \"true\"\n"
    ));
    config::load(wt.path()).expect("load")
}

#[test]
fn without_an_idle_section_instances_stop_after_four_hours() {
    let window = idle_config("").idle_window().expect("window");
    assert_eq!(window, Some(std::time::Duration::from_secs(4 * 3600)));
}

#[test]
fn an_explicit_window_overrides_the_default() {
    let window = idle_config("[idle]\nstop_after = \"90m\"\n")
        .idle_window()
        .expect("window");
    assert_eq!(window, Some(std::time::Duration::from_secs(90 * 60)));
}

#[test]
fn off_opts_a_repo_out_of_stopping_idle_instances() {
    let c = idle_config("[idle]\nstop_after = \"off\"\n");
    assert_eq!(c.idle_window().expect("window"), None);
}

#[test]
fn setup_inputs_reject_ambiguous_or_invalid_declarations() {
    for (setup, inputs, extra, expected) in [
        ("", "[\"uv.lock\"]", "", "requires setup"),
        (
            "setup = 'uv sync'",
            "[\"uv.lock\"]",
            "cache = {path = '.venv', key = ['uv.lock']}",
            "cannot combine",
        ),
        ("setup = 'uv sync'", "[]", "", "at least one"),
        ("setup = 'uv sync'", "[\"../uv.lock\"]", "", "relative"),
        ("setup = 'uv sync'", "[\"/uv.lock\"]", "", "relative"),
        ("setup = 'uv sync'", "[\"\"]", "", "relative"),
    ] {
        let config = format!(
            "version = 1\n[ports]\nnames = ['web']\n[[service]]\nname = 'web'\ncommand = 'sleep 60'\n{setup}\nsetup_inputs = {inputs}\n{extra}\n"
        );
        let error = format!("{:#}", config::parse(&config).unwrap_err());
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn admission_config_rejects_invalid_limits() {
    for fields in [
        "max_load = 0",
        "max_load = -1",
        "max_load = nan",
        "max_load = inf",
        "timeout = '0s'",
        "timeout = 'later'",
        "timeout = '18446744073709551615d'",
    ] {
        let error =
            grove::config::parse(&format!("version = 1\n[admission]\n{fields}\n")).unwrap_err();
        assert!(format!("{error:#}").contains("admission"), "{error:#}");
    }
    assert!(grove::config::parse("version = 1\n[admission]\nmax_load = 12.5").is_ok());
}
