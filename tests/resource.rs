use grove::config;
use grove::resource::{self, Decision};
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::{FromRawFd, OwnedFd};

fn mongo(port: u16) -> config::Resource {
    let toml = format!(
        r#"
version = 1

[[resource]]
name = "mongo"
kind = "docker-shared"
image = "mongo:8.0.30"
args = ["--replSet", "rs0"]
port = {port}
init = "rs.initiate()"
db_name = "app_{{{{ slug }}}}"
"#
    );
    config::parse(&toml)
        .expect("parse")
        .resources
        .pop()
        .expect("one resource")
}

/// A port held but never listened on: connections are refused, and while the socket lives
/// no parallel test can be handed the same port. A released "free" port can be reused by
/// the next test that binds port 0, which then answers and turns Start into Reuse.
fn an_unreachable_port() -> (OwnedFd, u16) {
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_addr.s_addr = u32::from(Ipv4Addr::LOCALHOST).to_be();
    let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    assert!(raw >= 0, "socket");
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    let addr_ptr = &mut addr as *mut libc::sockaddr_in as *mut libc::sockaddr;
    assert_eq!(unsafe { libc::bind(raw, addr_ptr, len) }, 0, "bind");
    assert_eq!(
        unsafe { libc::getsockname(raw, addr_ptr, &mut len) },
        0,
        "getsockname"
    );
    (socket, u16::from_be(addr.sin_port))
}

/// The arch box runs rootful Docker; the mac runs Docker under lima and forwards 27017
/// over SSH. "Start a container" is wrong there, so grove asks the port, not the
/// runtime.
#[test]
fn a_reachable_datastore_is_reused_rather_than_started() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();

    match resource::decide(&mongo(port)) {
        Decision::Reuse { port: found } => assert_eq!(found, port),
        Decision::Start(argv) => panic!("would have started a container: {argv:?}"),
    }
}

#[test]
fn an_absent_datastore_is_started_from_its_declared_image() {
    let (_held, port) = an_unreachable_port();

    let Decision::Start(argv) = resource::decide(&mongo(port)) else {
        panic!("should have decided to start a container");
    };

    let line = argv.join(" ");
    assert!(line.starts_with("run -d"), "{line}");
    assert!(line.contains("mongo:8.0.30"), "{line}");
    assert!(
        line.contains(&format!("{port}:{port}")),
        "must publish the declared port: {line}"
    );
    assert!(
        line.contains("--replSet rs0"),
        "declared args must reach the container command: {line}"
    );
    assert!(
        line.contains("grove-mongo"),
        "the container needs a stable name so a second run reuses it: {line}"
    );
}

/// Docker flags belong before the image; container args belong after it. Getting this
/// backwards makes docker treat `--replSet` as its own flag and fail obscurely.
#[test]
fn docker_flags_precede_the_image_and_container_arguments_follow_it() {
    let (_held, port) = an_unreachable_port();
    let Decision::Start(argv) = resource::decide(&mongo(port)) else {
        panic!("should start");
    };

    let image = argv
        .iter()
        .position(|a| a == "mongo:8.0.30")
        .expect("image");
    let repl = argv.iter().position(|a| a == "--replSet").expect("replSet");
    let publish = argv.iter().position(|a| a == "-p").expect("publish");
    let ulimit = argv.iter().position(|a| a == "--ulimit").expect("ulimit");

    let expected_limit = format!("nofile={0}:{0}", resource::NOFILE_LIMIT);
    assert_eq!(argv.get(ulimit + 1), Some(&expected_limit), "{argv:?}");
    assert!(publish < image, "{argv:?}");
    assert!(ulimit < image, "{argv:?}");
    assert!(image < repl, "{argv:?}");
}

/// An uncapped json-file log grew to 10 GB on a crash-looping mongod; every container
/// grove creates rotates its own.
#[test]
fn started_containers_cap_their_log() {
    let (_held, port) = an_unreachable_port();
    let Decision::Start(argv) = resource::decide(&mongo(port)) else {
        panic!("should start");
    };

    let image = argv
        .iter()
        .position(|a| a == "mongo:8.0.30")
        .expect("image");
    let options: Vec<&str> = argv
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--log-opt")
        .map(|(i, _)| {
            assert!(i < image, "{argv:?}");
            argv[i + 1].as_str()
        })
        .collect();
    assert_eq!(options, ["max-size=100m", "max-file=3"], "{argv:?}");
}

#[test]
fn the_instance_database_name_is_reported_for_purging() {
    let command = resource::drop_database_command(&mongo(27017), "app_feat_search");

    let line = command.join(" ");
    assert!(line.contains("app_feat_search"), "{line}");
    assert!(line.contains("dropDatabase"), "{line}");
}

/// `ensure` asks the port rather than the container runtime, and dropping has to work the
/// same way — the datastore is often one grove did not start, whose container has a name
/// grove never chose. Reaching it over the port works whether it is a local container, a
/// VM, or a forwarded socket.
#[test]
fn dropping_a_database_reaches_the_datastore_by_port() {
    let command = resource::drop_database_command(&mongo(27017), "app_feat_search").join(" ");

    assert!(
        command.contains("27017"),
        "must address the port: {command}"
    );
    assert!(command.contains("app_feat_search"), "{command}");
    assert!(command.contains("dropDatabase"), "{command}");
    assert!(
        !command.contains("exec"),
        "a `docker exec` only reaches a container grove started: {command}"
    );
}

#[test]
fn mongo_readiness_bounds_failed_and_hung_clients() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    for body in ["#!/bin/sh\nexit 1\n", "#!/bin/sh\nexec sleep 60\n"] {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".venv/bin")).unwrap();
        let python = cwd.path().join(".venv/bin/python");
        std::fs::write(&python, body).unwrap();
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
        let began = Instant::now();
        let result =
            grove::mongo::wait_ready(27017, cwd.path(), Duration::from_millis(250), || Ok(()));
        assert!(result.is_err(), "unready client must not pass");
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "hung probe exceeded the total deadline"
        );
    }
}

/// A probe against a forwarder whose mongod is gone can hang for its whole budget; the
/// container dying has to cut it short rather than wait for the next attempt.
#[test]
fn mongo_readiness_ends_mid_probe_when_the_container_dies() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".venv/bin")).unwrap();
    let python = cwd.path().join(".venv/bin/python");
    std::fs::write(&python, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    let calls = std::cell::Cell::new(0);
    let began = Instant::now();
    let result = grove::mongo::wait_ready(27017, cwd.path(), Duration::from_secs(60), || {
        calls.set(calls.get() + 1);
        if calls.get() > 1 {
            anyhow::bail!("`mongo` exited with code 133")
        }
        Ok(())
    });
    let error = format!(
        "{:#}",
        result.expect_err("a dead container must end the wait")
    );
    assert!(error.contains("exited with code 133"), "{error}");
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "waited {:?} on a hung probe",
        began.elapsed()
    );
}
