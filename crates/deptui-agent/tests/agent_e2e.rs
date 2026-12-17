//! End-to-end tests of the deptui-agent binary: a real local git repo,
//! PATH-shim `nix` and `deploy` binaries, and the actual executable via
//! `CARGO_BIN_EXE_deptui-agent`. Covers the oneshot `check` pipeline
//! (deploy on update, park on failure, no same-commit retry) and the
//! daemon's socket API driven through the client verbs.
//!
//! Shims go to the child's PATH only (no process-global mutation), so
//! no `#[serial]` is needed here.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;

const NODES_JSON: &str =
    r#"{"web":{"hostname":"web.lan","sshUser":"root","profiles":{"system":{"user":null}}}}"#;

struct Env {
    _shims: TempDir,
    shim_path: String,
    repo: TempDir,
    state: TempDir,
    config_path: PathBuf,
    /// Every `deploy` invocation appends its argv here.
    deploy_log: PathBuf,
    /// While this file exists, the `ssh` shim reports the host down.
    down_marker: PathBuf,
    /// While this file exists, the `ssh` shim answers like sshd
    /// rejecting our key — the host is up, we are locked out.
    denied_marker: PathBuf,
    /// While this file exists, the `ssh` shim answers like a host
    /// whose port 22 accepted the connection but sshd never sent its
    /// banner (CRLF-separated, like the real thing).
    stalled_marker: PathBuf,
    /// The ssh shim answers `readlink` commands with this file's
    /// contents (absent → empty, like a host with no answer) — the
    /// "what the host is running" knob for the drift-guard tests.
    remote_path: PathBuf,
    /// The ssh shim answers `nixos-version --json` with this file's
    /// contents — the running generation's provenance.
    conf_rev: PathBuf,
    /// The ssh shim answers the boot-state read (system profile, then
    /// booted system, one per line) with this file's contents.
    boot_state: PathBuf,
    /// Every `git-crypt` invocation appends its argv here; `unlock`
    /// also drops the real tool's `.git/git-crypt/keys/default` marker
    /// in the cwd (the clone).
    git_crypt_log: PathBuf,
}

fn setup(deploy_exit: i32) -> Env {
    // The general tests predate first-encounter adoption and exercise
    // the deploy pipeline itself; opting into bootstrap deploys keeps
    // them meaningful. Adoption has its own tests below.
    setup_with(deploy_exit, "bootstrap = \"deploy\"\n")
}

fn setup_with(deploy_exit: i32, extra_host_cfg: &str) -> Env {
    let shims = TempDir::new().unwrap();
    let deploy_log = shims.path().join("deploy-calls.log");

    // `nix` shim: flake discovery JSON on stdout.
    let nix = shims.path().join("nix");
    fs::write(&nix, format!("#!/bin/sh\nprintf '%s' '{NODES_JSON}'\n")).unwrap();
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();

    // `deploy` shim: record argv, emit a line, controlled exit.
    let deploy = shims.path().join("deploy");
    fs::write(
        &deploy,
        format!(
            "#!/bin/sh\necho \"$@\" >> {}\necho deploying\nexit {deploy_exit}\n",
            deploy_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&deploy, fs::Permissions::from_mode(0o755)).unwrap();

    // `ssh` shim: up unless the down-marker exists. The catch-up probe
    // (and the daemon's rechecks) go through this. `readlink` and
    // `nixos-version` remote commands answer from control files so the
    // drift-guard paths are testable; absent files → empty output,
    // which is what the pre-guard shim produced.
    let down_marker = shims.path().join("host-down");
    let denied_marker = shims.path().join("host-denied");
    let stalled_marker = shims.path().join("host-stalled");
    let remote_path = shims.path().join("remote-path");
    let conf_rev = shims.path().join("conf-rev");
    let boot_state = shims.path().join("boot-state");
    let ssh = shims.path().join("ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\n\
             if [ -e {down} ]; then echo 'Connection refused' >&2; exit 255; fi\n\
             if [ -e {denied} ]; then echo 'root@web.lan: Permission denied (publickey).' >&2; exit 255; fi\n\
             if [ -e {stalled} ]; then printf 'Connection timed out during banner exchange\\r\\nConnection to 10.0.0.2 port 22 timed out\\r\\n' >&2; exit 255; fi\n\
             case \"$*\" in\n\
             *nixos-version*) cat {conf} 2>/dev/null; exit 0;;\n\
             *booted-system*) cat {boot} 2>/dev/null; exit 0;;\n\
             *readlink*) cat {path} 2>/dev/null; exit 0;;\n\
             esac\n\
             exit 0\n",
            down = down_marker.display(),
            denied = denied_marker.display(),
            stalled = stalled_marker.display(),
            conf = conf_rev.display(),
            boot = boot_state.display(),
            path = remote_path.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();

    // `git-crypt` shim: record argv; `unlock` leaves the marker the
    // real tool would, so the agent's skip-if-unlocked check works.
    let git_crypt_log = shims.path().join("git-crypt-calls.log");
    let git_crypt = shims.path().join("git-crypt");
    fs::write(
        &git_crypt,
        format!(
            "#!/bin/sh\n\
             echo \"$@\" >> {log}\n\
             if [ \"$1\" = \"unlock\" ]; then mkdir -p .git/git-crypt/keys && touch .git/git-crypt/keys/default; fi\n\
             exit 0\n",
            log = git_crypt_log.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&git_crypt, fs::Permissions::from_mode(0o755)).unwrap();

    let shim_path = format!(
        "{}:{}",
        shims.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // A real git repo to watch.
    let repo = TempDir::new().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main", "."]);
    fs::write(repo.path().join("flake.nix"), "{}").unwrap();
    git(repo.path(), &["add", "flake.nix"]);
    git(repo.path(), &["commit", "-qm", "one"]);

    let state = TempDir::new().unwrap();
    let config_path = state.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"
state_dir = "{state}"
socket = "{state}/agent.sock"

[[watch]]
name = "infra"
repo = "{repo}"
branch = "main"
interval = "1h"
offline_recheck = "1s"

[watch.hosts.web]
{extra_host_cfg}
"#,
            state = state.path().display(),
            repo = repo.path().display(),
        ),
    )
    .unwrap();

    Env {
        _shims: shims,
        shim_path,
        repo,
        state,
        config_path,
        deploy_log,
        down_marker,
        denied_marker,
        stalled_marker,
        remote_path,
        conf_rev,
        boot_state,
        git_crypt_log,
    }
}

/// Append watch-level config lines to the generated config file.
fn add_watch_cfg(env: &Env, lines: &str) {
    let cfg = fs::read_to_string(&env.config_path).unwrap().replace(
        "offline_recheck = \"1s\"\n",
        &format!("offline_recheck = \"1s\"\n{lines}"),
    );
    fs::write(&env.config_path, cfg).unwrap();
}

fn commit(env: &Env, content: &str) {
    fs::write(env.repo.path().join("flake.nix"), content).unwrap();
    git(env.repo.path(), &["add", "flake.nix"]);
    git(env.repo.path(), &["commit", "-qm", content]);
}

fn head_rev(env: &Env) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(env.repo.path())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Flip the approved bit in the state file directly — the oneshot
/// `check` tests have no daemon socket to send `approve` through, and
/// the state file is a documented, deletable plain-JSON contract.
fn approve_in_state(env: &Env) {
    let p = env.state.path().join("state.json");
    let mut v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
    v["watches"]["infra"]["hosts"]["web"]["approved"] = serde_json::Value::Bool(true);
    fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();
}

/// Set `boot_next` the way `deptui-agent boot-next` does, for the
/// oneshot `check` tests (no daemon socket there).
fn boot_next_in_state(env: &Env) {
    let p = env.state.path().join("state.json");
    let mut v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
    v["watches"]["infra"]["hosts"]["web"]["boot_next"] = serde_json::Value::Bool(true);
    fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();
}

fn web_state(env: &Env) -> serde_json::Value {
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    state["watches"]["infra"]["hosts"]["web"].clone()
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn agent(env: &Env, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&env.config_path)
        .args(args)
        .env("PATH", &env.shim_path)
        .output()
        .unwrap()
}

fn deploy_calls(env: &Env) -> Vec<String> {
    fs::read_to_string(&env.deploy_log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn check_deploys_update_then_is_idempotent() {
    let env = setup(0);

    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = deploy_calls(&env);
    assert_eq!(calls.len(), 1, "one deploy for the initial revision");
    assert!(
        calls[0].contains("#web"),
        "deploy target names the node: {}",
        calls[0]
    );
    // The flake ref is the agent's private clone, not the watched repo.
    let clone = env.state.path().join("clones/infra");
    assert!(calls[0].starts_with(&format!("{}#web", clone.display())));
    assert!(env.repo.path().join(".git").exists());

    // Same revision again: nothing to do.
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("up to date"));
    assert_eq!(deploy_calls(&env).len(), 1, "no second deploy");

    // A new commit deploys again.
    fs::write(env.repo.path().join("flake.nix"), "{ two = 1; }").unwrap();
    git(env.repo.path(), &["add", "flake.nix"]);
    git(env.repo.path(), &["commit", "-qm", "two"]);
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 2);
}

#[test]
fn failed_deploy_parks_host_until_new_revision() {
    let env = setup(1);

    let out = agent(&env, &["check"]);
    assert!(!out.status.success(), "check exits non-zero on failure");
    assert_eq!(deploy_calls(&env).len(), 1);

    // Same revision: parked, not retried.
    let out = agent(&env, &["check"]);
    assert!(out.status.success(), "parked host is not an error");
    assert_eq!(deploy_calls(&env).len(), 1, "no same-commit retry");

    // New revision: retried (and fails again — still one new call).
    fs::write(env.repo.path().join("flake.nix"), "{ two = 1; }").unwrap();
    git(env.repo.path(), &["add", "flake.nix"]);
    git(env.repo.path(), &["commit", "-qm", "two"]);
    let out = agent(&env, &["check"]);
    assert!(!out.status.success());
    assert_eq!(deploy_calls(&env).len(), 2);

    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let failed = &state["watches"]["infra"]["hosts"]["web"]["failed"];
    assert!(failed["rev"].is_string(), "failed marker recorded: {state}");
}

#[test]
fn daemon_serves_status_pause_kick_over_socket() {
    let env = setup(0);
    let socket = env.state.path().join("agent.sock");

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&env.config_path)
        .arg("run")
        .env("PATH", &env.shim_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let wait_for = |what: &str, mut cond: Box<dyn FnMut() -> bool>| {
        let start = Instant::now();
        while !cond() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for("socket", Box::new(|| socket.exists()));

    // Status over the socket (client verb → HTTP → daemon → back).
    let out = agent(&env, &["status", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["watches"][0]["name"], "infra");

    // Pause globally; status reflects it.
    let out = agent(&env, &["pause"]);
    assert!(out.status.success());
    let out = agent(&env, &["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["paused"], true);
    let out = agent(&env, &["resume"]);
    assert!(out.status.success());

    // boot-next is runtime state on the socket: set, shown, withdrawn.
    let out = agent(&env, &["boot-next", "web"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = agent(&env, &["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["watches"][0]["hosts"][0]["boot_next"], true);
    let out = agent(&env, &["boot-next", "web", "--revoke"]);
    assert!(out.status.success());
    let out = agent(&env, &["boot-next", "nope"]);
    assert!(!out.status.success(), "an unknown host is refused");

    // The startup poll (or our kick) deploys the initial revision.
    let out = agent(&env, &["kick"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    {
        let env = &env;
        wait_for(
            "deploy to run",
            Box::new(move || {
                let out = agent(env, &["status", "--json"]);
                let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                status["watches"][0]["hosts"][0]["deployed_rev"].is_string()
            }),
        );
    }
    assert!(!deploy_calls(&env).is_empty());

    // History knows about the run.
    let out = agent(&env, &["history", "--json"]);
    let runs: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        runs.as_array().map(|a| !a.is_empty()).unwrap_or(false),
        "{runs}"
    );

    // Unknown watch is a clean client-side error, not a daemon crash.
    let out = agent(&env, &["kick", "--watch", "nope"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown watch"));

    // SIGTERM: clean shutdown.
    unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
    let start = Instant::now();
    loop {
        if let Some(st) = daemon.try_wait().unwrap() {
            assert!(st.success(), "daemon exited {st:?}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "daemon ignored SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn offline_host_is_pending_not_failed_and_catches_up() {
    let env = setup(0);
    fs::write(&env.down_marker, "").unwrap();

    // Down at deploy time: not an error, no deploy attempt, no parking.
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "offline is pending, not failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("offline"));
    assert_eq!(deploy_calls(&env).len(), 0, "no deploy while down");
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let host = &state["watches"]["infra"]["hosts"]["web"];
    assert!(host["failed"].is_null(), "not parked: {state}");
    assert_eq!(host["offline"]["target"], "root@web.lan");
    assert!(host["offline"]["rev"].is_string());

    // Back online: the pending update lands and the marker clears.
    fs::remove_file(&env.down_marker).unwrap();
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 1);
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let host = &state["watches"]["infra"]["hosts"]["web"];
    assert!(host["offline"].is_null(), "marker cleared: {state}");
    assert!(host["deployed"]["rev"].is_string());
}

/// A host that answers but refuses the key is pending like an offline
/// one (fixing the key is enough — no approval, no new commit), but
/// its state says `denied` so no view draws it as asleep. It also
/// supersedes an older park: the stale "failed at R" next to
/// "pending at S" was unreadable.
#[test]
fn denied_host_is_pending_flagged_and_supersedes_old_failure() {
    let env = setup(1);
    // Round one: deploy fails → parked at rev A.
    let out = agent(&env, &["check"]);
    assert!(!out.status.success());
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let rev_a = state["watches"]["infra"]["hosts"]["web"]["failed"]["rev"]
        .as_str()
        .unwrap()
        .to_string();

    // Round two: new commit, host now refuses our key.
    commit(&env, "two");
    fs::write(&env.denied_marker, "").unwrap();
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "denied is pending, not failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("denied"), "{stdout}");
    assert!(stdout.contains("Permission denied"), "{stdout}");
    assert_eq!(
        deploy_calls(&env).len(),
        1,
        "no deploy attempt while locked out"
    );
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let host = &state["watches"]["infra"]["hosts"]["web"];
    assert!(
        host["failed"].is_null(),
        "park at {rev_a} survived a newer pending round: {state}"
    );
    assert_eq!(host["offline"]["kind"], "denied", "{state}");
    assert_ne!(host["offline"]["rev"].as_str().unwrap(), rev_a);
    assert_eq!(
        host["unreachable"],
        "root@web.lan: Permission denied (publickey)."
    );

    // Key fixed: the pending update is attempted at once (the shim
    // still fails it, which parks the host at the *new* revision —
    // the pending marker gives way to the fresh, current failure).
    fs::remove_file(&env.denied_marker).unwrap();
    let _ = agent(&env, &["check"]);
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let host = &state["watches"]["infra"]["hosts"]["web"];
    assert!(host["offline"].is_null(), "marker cleared: {state}");
    assert_ne!(host["failed"]["rev"].as_str().unwrap(), rev_a);
    assert_eq!(
        deploy_calls(&env).len(),
        2,
        "deploy attempted once the key works"
    );
}

/// Port open, no ssh banner: pending with its own kind, and the
/// two-line stderr is stored as one `; `-joined line — the raw CRLF
/// rendered as two sentences run together in the status row.
#[test]
fn stalled_host_is_pending_with_its_own_kind_and_one_line_reason() {
    let env = setup(0);
    fs::write(&env.stalled_marker, "").unwrap();
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ssh unresponsive"), "{stdout}");
    assert_eq!(deploy_calls(&env).len(), 0);
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let host = &state["watches"]["infra"]["hosts"]["web"];
    assert_eq!(host["offline"]["kind"], "stalled", "{state}");
    assert_eq!(
        host["unreachable"],
        "Connection timed out during banner exchange; Connection to 10.0.0.2 port 22 timed out"
    );

    fs::remove_file(&env.stalled_marker).unwrap();
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 1);
}

#[test]
fn catch_up_off_attempts_deploy_while_down() {
    let env = setup_with(0, "bootstrap = \"deploy\"\ncatch_up = false\n");
    fs::write(&env.down_marker, "").unwrap();

    // No pre-probe: the deploy is attempted regardless (our shim
    // "succeeds" — the point is that the attempt happened).
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(deploy_calls(&env).len(), 1, "deploy attempted while down");
}

#[test]
fn daemon_recheck_deploys_when_host_returns() {
    let env = setup(0);
    fs::write(&env.down_marker, "").unwrap();
    let socket = env.state.path().join("agent.sock");

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&env.config_path)
        .arg("run")
        .env("PATH", &env.shim_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let wait_for = |what: &str, mut cond: Box<dyn FnMut() -> bool + '_>| {
        let start = Instant::now();
        while !cond() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for("socket", Box::new(|| socket.exists()));

    let host_field = |field: &str| -> serde_json::Value {
        let out = agent(&env, &["status", "--json"]);
        let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        status["watches"][0]["hosts"][0][field].clone()
    };

    let out = agent(&env, &["kick"]);
    assert!(out.status.success());
    wait_for(
        "offline marker",
        Box::new(|| host_field("offline_rev").is_string()),
    );
    assert_eq!(deploy_calls(&env).len(), 0);

    // Host comes back: the 1s recheck notices and the update lands
    // without any human involvement.
    fs::remove_file(&env.down_marker).unwrap();
    wait_for(
        "catch-up deploy",
        Box::new(|| host_field("deployed_rev").is_string()),
    );
    assert!(!deploy_calls(&env).is_empty());
    assert!(host_field("offline_rev").is_null());

    unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
    let _ = daemon.wait();
}

/// Cancel stops a run in flight: the deploy's process group dies, the
/// host parks at that revision (message says "cancelled", no failure
/// spam), and the next poll does NOT resume the run.
#[test]
fn cancel_stops_a_running_deploy_and_parks_the_host() {
    let env = setup(0);
    // Slow deploy: writes a start marker, then hangs far longer than
    // the test — only a real process-group kill ends it.
    let deploy = env._shims.path().join("deploy");
    let started = env._shims.path().join("deploy-started");
    fs::write(
        &deploy,
        format!(
            "#!/bin/sh\necho \"$@\" >> {}\ntouch {}\nsleep 300\n",
            env.deploy_log.display(),
            started.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&deploy, fs::Permissions::from_mode(0o755)).unwrap();

    let socket = env.state.path().join("agent.sock");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&env.config_path)
        .arg("run")
        .env("PATH", &env.shim_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let wait_for = |what: &str, mut cond: Box<dyn FnMut() -> bool + '_>| {
        let start = Instant::now();
        while !cond() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for("socket", Box::new(|| socket.exists()));

    // No run yet: cancel is a clean error, not a crash.
    let out = agent(&env, &["cancel"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no run in progress"));

    let out = agent(&env, &["kick"]);
    assert!(out.status.success());
    wait_for("deploy to start", Box::new(|| started.exists()));

    let out = agent(&env, &["cancel"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("cancelling run"));

    // The run ends promptly (TERM → 3s grace → KILL is the ceiling,
    // not the 300s sleep), and the host is parked with a message that
    // says cancelled, not a fake failure.
    {
        let env = &env;
        wait_for(
            "run to finish as cancelled",
            Box::new(move || {
                let out = agent(env, &["status", "--json"]);
                let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                let host = &status["watches"][0]["hosts"][0];
                host["failed_message"]
                    .as_str()
                    .is_some_and(|m| m.contains("cancelled"))
            }),
        );
    }
    let out = agent(&env, &["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        status["watches"][0]["hosts"][0]["deployed_rev"].is_null(),
        "cancelled deploy must not count as deployed: {status}"
    );

    // Parked: another kick at the same revision starts nothing.
    let calls_before = deploy_calls(&env).len();
    let out = agent(&env, &["kick"]);
    assert!(out.status.success());
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        deploy_calls(&env).len(),
        calls_before,
        "same-revision kick after cancel must not redeploy"
    );

    // Approval lifts the park: it buys exactly one more round at this
    // revision (there is no separate force-deploy). Swap the shim for
    // a fast success first — the hanging one served its purpose.
    fs::write(
        &deploy,
        format!(
            "#!/bin/sh\necho \"$@\" >> {}\nexit 0\n",
            env.deploy_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&deploy, fs::Permissions::from_mode(0o755)).unwrap();
    let out = agent(&env, &["approve", "web", "--watch", "infra"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = agent(&env, &["kick"]);
    assert!(out.status.success());
    {
        let env = &env;
        wait_for(
            "approved redeploy after cancel",
            Box::new(move || {
                let out = agent(env, &["status", "--json"]);
                let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                status["watches"][0]["hosts"][0]["deployed_rev"].is_string()
            }),
        );
    }
    assert_eq!(
        deploy_calls(&env).len(),
        calls_before + 1,
        "the approved round redeploys exactly once"
    );

    unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
    let _ = daemon.wait();
}

/// An agent with no watches yet must still start and serve its API —
/// the install-first, configure-later flow (and TUI discovery) depend
/// on it. The oneshot verbs still refuse.
#[test]
fn daemon_runs_and_answers_with_zero_watches() {
    let state = TempDir::new().unwrap();
    let config_path = state.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            "state_dir = \"{0}\"\nsocket = \"{0}/agent.sock\"\n",
            state.path().display()
        ),
    )
    .unwrap();
    let socket = state.path().join("agent.sock");

    let agent = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
            .arg("--config")
            .arg(&config_path)
            .args(args)
            .output()
            .unwrap()
    };

    // check refuses: nothing to do is an error for a oneshot.
    let out = agent(&["check"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no watches"));

    // The daemon serves — with its own HOME and identity, distinct
    // from the invoking test process's.
    let home = TempDir::new().unwrap();
    fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let ok = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-q", "-f"])
        .arg(home.path().join(".ssh/id_ed25519"))
        .status()
        .unwrap();
    assert!(ok.success());
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&config_path)
        .arg("run")
        .env("HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !socket.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "daemon with zero watches must still bind its socket"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = agent(&["status", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["watches"].as_array().map(Vec::len), Some(0));

    // `pubkey` must answer with the DAEMON's identity, not the
    // invoking user's — over ssh those differ, which is the whole
    // point of serving it through the socket.
    let out = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&config_path)
        .arg("pubkey")
        .env("HOME", "/nonexistent-caller-home")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = fs::read_to_string(home.path().join(".ssh/id_ed25519.pub")).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        expected.trim(),
        "pubkey must be the daemon's key"
    );

    unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
    let _ = daemon.wait();
}

/// First-encounter adoption (the unintended-rollback fix): a fresh
/// agent must never blind-deploy a host it has never touched. The
/// probe (shimmed to fail here → "differs") holds instead, `check`
/// still exits 0, and the same revision is not re-probed.
#[test]
fn first_encounter_holds_instead_of_deploying() {
    let env = setup_with(0, "");

    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "held is not a failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("HELD"));
    assert_eq!(deploy_calls(&env).len(), 0, "no deploy on first encounter");
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    let host = &state["watches"]["infra"]["hosts"]["web"];
    assert!(host["held"]["rev"].is_string(), "{state}");
    assert!(host["deployed"].is_null());

    // Same revision again: parked, no re-probe spam.
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 0);
}

/// The daemon does not poll at startup — only the schedule, a kick,
/// or offline catch-up trigger runs. A kick on a fresh agent holds;
/// approval makes the *next* round deploy (never immediately).
#[test]
fn daemon_waits_for_cadence_and_approval_takes_next_round() {
    let env = setup_with(0, "");
    let socket = env.state.path().join("agent.sock");

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&env.config_path)
        .arg("run")
        .env("PATH", &env.shim_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let wait_for = |what: &str, mut cond: Box<dyn FnMut() -> bool + '_>| {
        let start = Instant::now();
        while !cond() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for("socket", Box::new(|| socket.exists()));

    let host_field = |field: &str| -> serde_json::Value {
        let out = agent(&env, &["status", "--json"]);
        let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        status["watches"][0]["hosts"][0][field].clone()
    };

    // validate goes through the daemon (its clones, its identity) —
    // the caller's own context must not matter.
    let out = agent(&env, &["validate"]);
    assert!(
        out.status.success(),
        "daemon-side validate failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report = String::from_utf8_lossy(&out.stdout);
    assert!(report.contains("web (root@web.lan) ok"), "{report}");

    // No startup poll: several seconds in, nothing has happened (the
    // watch interval is 1h).
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(deploy_calls(&env).len(), 0, "startup must not poll");
    assert!(host_field("held_rev").is_null(), "startup must not probe");

    // kick → first encounter → held, still no deploy.
    let out = agent(&env, &["kick"]);
    assert!(out.status.success());
    wait_for(
        "hold marker",
        Box::new(|| host_field("held_rev").is_string()),
    );
    assert_eq!(deploy_calls(&env).len(), 0);

    // Approval alone deploys nothing — the ok is for the next round.
    let out = agent(&env, &["approve", "web", "--watch", "infra"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("next update round"));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        deploy_calls(&env).len(),
        0,
        "approve must not deploy immediately"
    );

    // Revoke + re-approve round-trips.
    let out = agent(&env, &["approve", "web", "--watch", "infra", "--revoke"]);
    assert!(out.status.success());
    let out = agent(&env, &["approve", "web", "--watch", "infra"]);
    assert!(out.status.success());

    // The next round (a kick here; a scheduled poll in real life)
    // consumes the approval and deploys — the same revision the hold
    // parked, which approval unlocks.
    let out = agent(&env, &["kick"]);
    assert!(out.status.success());
    wait_for(
        "approved deploy",
        Box::new(|| host_field("deployed_rev").is_string()),
    );
    assert_eq!(deploy_calls(&env).len(), 1);
    assert!(host_field("held_rev").is_null(), "hold cleared by adoption");
    assert_eq!(
        host_field("approved"),
        serde_json::Value::Bool(false),
        "approval consumed"
    );

    unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
    let _ = daemon.wait();
}

/// git-crypt watches: the agent unlocks its clone once with the
/// exported key, later rounds skip the unlock (marker present), and
/// the filter config is re-pinned to PATH resolution so a GC'd
/// git-crypt store path can't break future checkouts.
#[test]
fn git_crypt_watch_unlocks_once_and_repins_filters() {
    let env = setup(0);
    let key = env.state.path().join("gc.key");
    fs::write(&key, "exported-key-bytes").unwrap();
    add_watch_cfg(
        &env,
        &format!("git_crypt_key_file = \"{}\"\n", key.display()),
    );

    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(deploy_calls(&env).len(), 1);

    let clone = env.state.path().join("clones/infra");
    assert!(clone.join(".git/git-crypt/keys/default").exists());
    let gc_calls = fs::read_to_string(&env.git_crypt_log).unwrap();
    assert_eq!(
        gc_calls.trim(),
        format!("unlock {}", key.display()),
        "exactly one unlock, with the key"
    );
    let smudge = Command::new("git")
        .args([
            "-C",
            &clone.to_string_lossy(),
            "config",
            "filter.git-crypt.smudge",
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&smudge.stdout).trim(),
        "\"git-crypt\" smudge",
        "filter must resolve git-crypt via PATH"
    );

    // Next update: no second unlock, deploy proceeds normally.
    commit(&env, "{ two = 1; }");
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 2);
    let gc_calls = fs::read_to_string(&env.git_crypt_log).unwrap();
    assert_eq!(gc_calls.lines().count(), 1, "already unlocked: {gc_calls}");
}

/// A configured-but-missing key file is a loud setup failure naming
/// the option, not a deploy of ciphertext.
#[test]
fn git_crypt_missing_key_fails_loudly() {
    let env = setup(0);
    add_watch_cfg(&env, "git_crypt_key_file = \"/nonexistent/gc.key\"\n");

    let out = agent(&env, &["check"]);
    assert!(!out.status.success(), "missing key must fail the run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("git_crypt_key_file") && stdout.contains("does not exist"),
        "{stdout}"
    );
    assert_eq!(deploy_calls(&env).len(), 0, "nothing deployed");
}

/// The drift guard: after the agent has deployed a host, an
/// out-of-band change holds the next update instead of overwriting it
/// — unless the running generation's `configurationRevision` is in
/// the watched history (a manual deploy of committed work), or the
/// human approves.
#[test]
fn drift_guard_protects_out_of_band_changes() {
    let env = setup(0); // bootstrap = "deploy": first deploy is blind
    let first_rev = head_rev(&env);
    fs::write(&env.remote_path, "/nix/store/aaa-system\n").unwrap();

    // Deploy #1: the read-back arms the guard.
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(deploy_calls(&env).len(), 1);
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(env.state.path().join("state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["watches"]["infra"]["hosts"]["web"]["deployed_toplevels"]["system"],
        "/nix/store/aaa-system",
        "baseline recorded: {state}"
    );

    // New commit, host untouched since our deploy: a normal update.
    commit(&env, "{ two = 1; }");
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 2);

    // Out-of-band change with no provenance: HELD, nothing deployed.
    fs::write(&env.remote_path, "/nix/store/bbb-system\n").unwrap();
    commit(&env, "{ three = 1; }");
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "held is not a failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("HELD"), "{stdout}");
    assert!(
        stdout.contains("changed on the host since the agent's last deploy"),
        "{stdout}"
    );
    assert_eq!(deploy_calls(&env).len(), 2, "must not overwrite the WIP");

    // Same generation, but its configurationRevision is a commit in
    // the watched history: a manual deploy of committed work — the
    // next update goes through and re-arms on the new path.
    fs::write(
        &env.conf_rev,
        format!("{{\"configurationRevision\":\"{first_rev}\"}}\n"),
    )
    .unwrap();
    commit(&env, "{ four = 1; }");
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("in the watched history"),
        "escape-hatch note missing: {stdout}"
    );
    assert_eq!(deploy_calls(&env).len(), 3);

    // Out-of-band again, provenance now a dirty marker (no commit):
    // held; then approval buys exactly the next round through.
    fs::write(&env.remote_path, "/nix/store/ccc-system\n").unwrap();
    fs::write(&env.conf_rev, "{\"configurationRevision\":\"dirty\"}\n").unwrap();
    commit(&env, "{ five = 1; }");
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("HELD"));
    assert_eq!(deploy_calls(&env).len(), 3);

    approve_in_state(&env);
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(deploy_calls(&env).len(), 4, "approval unlocks the round");
}

/// `drift_guard = false` opts a host out entirely.
#[test]
fn drift_guard_can_be_disabled() {
    let env = setup_with(0, "bootstrap = \"deploy\"\ndrift_guard = false\n");
    fs::write(&env.remote_path, "/nix/store/aaa-system\n").unwrap();
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 1);

    fs::write(&env.remote_path, "/nix/store/bbb-system\n").unwrap();
    commit(&env, "{ two = 1; }");
    let out = agent(&env, &["check"]);
    assert!(out.status.success());
    assert_eq!(deploy_calls(&env).len(), 2, "guard off: deploys anyway");
}

/// A config change hands over exactly like a binary update: activation
/// never restarts the unit (self-deploy safety), so the daemon itself
/// must notice the unit's `--config` no longer matches what it loaded
/// and exit cleanly at idle. Same content at a new path stays put.
#[test]
fn idle_daemon_exits_cleanly_when_unit_names_new_config() {
    let state = TempDir::new().unwrap();
    let mk_cfg = |name: &str, extra: &str| {
        let p = state.path().join(name);
        fs::write(
            &p,
            format!(
                "state_dir = \"{0}\"\nsocket = \"{0}/agent.sock\"\n{extra}",
                state.path().display()
            ),
        )
        .unwrap();
        p
    };
    let cfg_a = mk_cfg("a.toml", "");
    // Identical bytes at a different path: no restart — the behavior
    // is the same, the path is not the point.
    let cfg_same = mk_cfg("same.toml", "");
    let unit = state.path().join("deptui-agent.service");
    let exe = env!("CARGO_BIN_EXE_deptui-agent");
    fs::write(
        &unit,
        format!(
            "[Service]\nExecStart={exe} --config {} run\n",
            cfg_same.display()
        ),
    )
    .unwrap();

    let mut daemon = Command::new(exe)
        .arg("--config")
        .arg(&cfg_a)
        .arg("run")
        .env("DEPTUI_AGENT_SELF_RESTART", "1")
        .env("DEPTUI_AGENT_SELF_CHECK_SECS", "1")
        .env("DEPTUI_AGENT_UNIT", &unit)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    std::thread::sleep(Duration::from_secs(3));
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "identical config content must not trigger a restart"
    );

    // Point the unit at genuinely different content: hand over.
    let cfg_b = mk_cfg("b.toml", "# changed\n");
    fs::write(
        &unit,
        format!(
            "[Service]\nExecStart={exe} --config {} run\n",
            cfg_b.display()
        ),
    )
    .unwrap();
    let start = Instant::now();
    loop {
        if let Some(st) = daemon.try_wait().unwrap() {
            assert!(st.success(), "handover must be a clean exit: {st:?}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "daemon did not hand over to the new config"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `pubkey` prints the public half and names the passphrase trap.
#[test]
fn pubkey_reads_and_diagnoses_identities() {
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("id_ed25519");
    let ok = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-q", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(ok.success());

    let out = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("pubkey")
        .arg("--key")
        .arg(&key)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("ssh-ed25519 "));

    // Passphrase-protected: refuse with the fix named. Remove the .pub
    // so the check derives from the private half.
    let locked = dir.path().join("locked");
    let ok = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "hunter2", "-q", "-f"])
        .arg(&locked)
        .status()
        .unwrap();
    assert!(ok.success());
    fs::remove_file(dir.path().join("locked.pub")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("pubkey")
        .arg("--key")
        .arg(&locked)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("passphrase"));
}

/// Self-restart-on-update: with DEPTUI_AGENT_SELF_RESTART set and the
/// installed unit's ExecStart naming a different binary, an idle
/// daemon exits cleanly (systemd's Restart=always then starts the new
/// one — here we just assert the clean handover exit).
#[test]
fn idle_daemon_exits_cleanly_when_unit_points_at_new_binary() {
    let state = TempDir::new().unwrap();
    let config_path = state.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            "state_dir = \"{0}\"\nsocket = \"{0}/agent.sock\"\n",
            state.path().display()
        ),
    )
    .unwrap();
    let unit = state.path().join("deptui-agent.service");
    fs::write(&unit, "[Service]\nExecStart=/bin/sh -c true\n").unwrap();

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_deptui-agent"))
        .arg("--config")
        .arg(&config_path)
        .arg("run")
        .env("DEPTUI_AGENT_SELF_RESTART", "1")
        .env("DEPTUI_AGENT_SELF_CHECK_SECS", "1")
        .env("DEPTUI_AGENT_UNIT", &unit)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let start = Instant::now();
    loop {
        if let Some(st) = daemon.try_wait().unwrap() {
            assert!(st.success(), "handover must be a clean exit: {st:?}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "daemon did not hand over to the newer binary"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `boot-next` deploys with `--boot`, and deploys keep using it until
/// the host is seen booted into the entry; then they switch again.
#[test]
fn boot_next_boots_until_the_host_runs_the_entry() {
    let env = setup(0);
    fs::write(&env.remote_path, "/nix/store/aaa-system\n").unwrap();
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!deploy_calls(&env)[0].contains("--boot"));

    // Requested: the next deploy installs a boot entry.
    boot_next_in_state(&env);
    fs::write(
        &env.boot_state,
        "/nix/store/bbb-system\n/nix/store/aaa-system\n",
    )
    .unwrap();
    commit(&env, "{ two = 1; }");
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        deploy_calls(&env)[1].contains("--boot"),
        "{:?}",
        deploy_calls(&env)
    );
    assert!(stdout.contains("as the next boot entry"), "{stdout}");
    let web = web_state(&env);
    assert_eq!(web["reboot_pending"], "/nix/store/bbb-system", "{web}");
    assert!(web.get("boot_next").is_none(), "consumed: {web}");
    assert_eq!(web["deployed_toplevels"]["system"], "/nix/store/bbb-system");

    // Not rebooted: the next update boots too, and the drift guard
    // compares the agent's boot entry (still bbb) rather than the old
    // running system (aaa), so it does not hold.
    commit(&env, "{ three = 1; }");
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("HELD"), "{stdout}");
    assert!(
        deploy_calls(&env)[2].contains("--boot"),
        "{:?}",
        deploy_calls(&env)
    );
    assert!(stdout.contains("is not running yet"), "{stdout}");
    assert_eq!(web_state(&env)["reboot_pending"], "/nix/store/bbb-system");

    // Rebooted into it: back to switch, nothing pending.
    fs::write(
        &env.boot_state,
        "/nix/store/bbb-system\n/nix/store/bbb-system\n",
    )
    .unwrap();
    fs::write(&env.remote_path, "/nix/store/bbb-system\n").unwrap();
    commit(&env, "{ four = 1; }");
    let out = agent(&env, &["check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("the pending reboot is done"), "{stdout}");
    assert!(
        !deploy_calls(&env)[3].contains("--boot"),
        "{:?}",
        deploy_calls(&env)
    );
    let web = web_state(&env);
    assert!(web.get("reboot_pending").is_none(), "{web}");
}
