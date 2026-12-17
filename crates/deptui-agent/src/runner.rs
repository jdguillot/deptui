//! One deploy run: checkout the detected revision, discover its
//! `deploy.nodes`, push every eligible host sequentially. Shared by the
//! daemon loop (which spawns it) and `check --once` (which awaits it
//! inline), so both paths cannot drift.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use tokio::sync::{broadcast, watch};

use std::process::Stdio;
use std::time::Duration;

use deptui_core::agentwire::{OfflineKind, Outcome};
use deptui_core::askpass::AskpassEnv;
use deptui_core::deploy::{self, DeployRequest, LogLine, Mode, ProfileInfo, ProfileSel};
use deptui_core::flake;
use deptui_core::host::{build_ssh_target, BootState};

use crate::config::{NotifyConfig, WatchConfig};
use crate::notify::{self, Event, EventKind};
use crate::state::{now_unix, HostRun, RunRecord, MAX_RUN_LOG};

/// Hosts to push in this run and why the others were left out is the
/// caller's business — the runner deploys exactly what it's given.
pub struct RunPlan {
    pub run_id: u64,
    pub rev: String,
    pub trigger: String,
    pub hosts: Vec<PlanHost>,
}

#[derive(Debug, Clone)]
pub struct PlanHost {
    pub name: String,
    /// First encounter: this agent has never deployed the host, so it
    /// must adopt (probe; deploy only if the target already matches or
    /// the host opted into bootstrap deploys), never blind-deploy —
    /// a repo that is *behind* the host would otherwise be rolled
    /// forward onto it as a rollback.
    pub adopt: bool,
    /// What the agent's last successful deploy left on the host, per
    /// profile — the drift guard's baseline. Empty disables the guard
    /// for this round: no record yet (pre-guard state, first deploy),
    /// or an approval standing in as the human's override.
    pub recorded_toplevels: std::collections::BTreeMap<String, String>,
    /// `boot-next` stands: deploy the system profile with `--boot`.
    pub boot_next: bool,
    /// A boot entry an earlier `--boot` deploy installed; until the host
    /// is seen booted into it, this round uses `--boot` too.
    pub reboot_pending: Option<String>,
}

/// How one host ended, when the deploy machinery itself didn't error.
pub enum DeployOutcome {
    Deployed {
        /// Remote profile paths read back after activation — the next
        /// round's drift-guard baseline. Empty when the read-back
        /// failed (guard disarms rather than holding on stale data).
        toplevels: std::collections::BTreeMap<String, String>,
        /// The system boot entry installed, when the system profile went
        /// out with `--boot`.
        reboot_pending: Option<String>,
    },
    /// The pre-deploy probe could not get in and `catch_up` is on: the
    /// update stays pending and the daemon re-probes `target`. `kind`
    /// separates a host that is simply down from one that answered
    /// and refused us, or answered and then hung — both of which are
    /// a human's problem, not a wait.
    Offline {
        target: String,
        message: String,
        kind: OfflineKind,
    },
    /// The user cancelled the run while this host was deploying; the
    /// process group has been torn down.
    Cancelled,
    /// First encounter and the target already runs the watched
    /// revision's closure: recorded as deployed, nothing pushed.
    Adopted {
        /// The paths the probe found running — same role as
        /// [`DeployOutcome::Deployed::toplevels`].
        toplevels: std::collections::BTreeMap<String, String>,
    },
    /// First encounter and the target runs something else: refused to
    /// deploy over it. The message says what differed.
    Held { message: String },
}

/// Why a BatchMode probe could not get in. Anything but `Down` means
/// the host *answered* on port 22 — sshd rejected our key, or accepted
/// the connection and never finished the handshake — so it is up and
/// waiting on a human, not asleep. Collapsing those into "offline"
/// made a locked-out or hung host look like a sleeping one in every
/// status view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreachable {
    pub kind: OfflineKind,
    /// What ssh said: lines trimmed and joined with `; ` (raw stderr
    /// carries `\r\n`, which a status row rendered as two sentences
    /// run together).
    pub message: String,
}

impl Unreachable {
    /// Upper-case headline for the `validate` report and the journal.
    pub fn headline(&self) -> String {
        match self.kind {
            OfflineKind::Down => format!("UNREACHABLE: {}", self.message),
            OfflineKind::Denied => format!("SSH DENIED (host is up): {}", self.message),
            OfflineKind::Stalled => {
                format!(
                    "SSH UNRESPONSIVE (port open, no handshake): {}",
                    self.message
                )
            }
        }
    }

    /// Short lower-case label for run logs: "offline", "ssh denied",
    /// "ssh unresponsive".
    pub fn label(&self) -> &'static str {
        match self.kind {
            OfflineKind::Down => "offline",
            OfflineKind::Denied => "ssh denied",
            OfflineKind::Stalled => "ssh unresponsive",
        }
    }
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// What kind of miss this ssh stderr describes. Best-effort text
/// match on OpenSSH's fixed phrasings — the exit status is 255 for
/// connection failures, auth failures, and handshake timeouts alike,
/// so the text is the only signal. Unknown phrasings fall through to
/// `Down`, which keeps the old behaviour.
pub fn classify_miss(stderr: &str) -> OfflineKind {
    const DENIED: &[&str] = &[
        "Permission denied",
        "Host key verification failed",
        "Too many authentication failures",
        "REMOTE HOST IDENTIFICATION HAS CHANGED",
        "no matching host key type",
        "no matching key exchange method",
        "no matching cipher",
        "Authentication failed",
    ];
    // Each of these is only printed after the TCP connection was
    // accepted: the host is up, sshd is not doing its part.
    const STALLED: &[&str] = &[
        "banner exchange",
        "kex_exchange_identification",
        "Connection closed by remote host",
        "Connection reset by peer",
    ];
    if DENIED.iter().any(|p| stderr.contains(p)) {
        OfflineKind::Denied
    } else if STALLED.iter().any(|p| stderr.contains(p)) {
        OfflineKind::Stalled
    } else {
        OfflineKind::Down
    }
}

/// ssh's stderr as one line: lossy-decoded, split on `\n`/`\r`, each
/// piece trimmed, empties dropped, joined with `; `.
pub fn tidy_stderr(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// BatchMode reachability probe, mirroring what a deploy will need.
/// Shared by the pre-deploy catch-up probe, the daemon's startup
/// validation, its offline rechecks, and the `validate` subcommand.
pub async fn check_reachable(
    target: &str,
    override_: &deptui_core::ssh::SshOverride,
) -> Result<(), Unreachable> {
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5"]);
    for arg in override_.ssh_args() {
        cmd.arg(arg);
    }
    cmd.arg(target)
        .arg("true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let down = |message: String| Unreachable {
        kind: OfflineKind::Down,
        message,
    };
    match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => {
            let message = tidy_stderr(&out.stderr);
            Err(Unreachable {
                kind: classify_miss(&message),
                message,
            })
        }
        Ok(Err(e)) => Err(down(format!("spawning ssh: {e}"))),
        Err(_) => Err(down("ssh probe timed out".to_string())),
    }
}

/// Human summary of a run's per-host outcomes — every category that
/// occurred, not just ok/failed ("0 ok, 0 failed" for a run that held
/// one host buried the actual result).
pub fn summarize_outcomes(hosts: &[HostRun]) -> String {
    let mut parts = Vec::new();
    for what in Outcome::ALL {
        let n = hosts.iter().filter(|h| h.outcome == what).count();
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    if parts.is_empty() {
        "nothing to do".to_string()
    } else {
        parts.join(", ")
    }
}

/// Does this deploy target the machine the agent itself runs on? A
/// self-deploy whose update changes deptui-agent.service can stop the
/// agent mid-run (see the module's restartOnUpdate option); the run
/// log flags it so the journal explains itself when that happens.
fn is_self_target(local_hostname: &str, node_hostname: &str) -> bool {
    if local_hostname.is_empty() {
        return false;
    }
    node_hostname == local_hostname
        || node_hostname == "localhost"
        || node_hostname.strip_suffix(".localdomain") == Some(local_hostname)
        || node_hostname
            .split('.')
            .next()
            .is_some_and(|short| short == local_hostname)
}

fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buffer and length are valid; gethostname NUL-terminates
    // on success (we also cap at the buffer's end defensively).
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// The agent never answers an ssh prompt: SSH_ASKPASS points at
/// `/bin/false`, so anything that would ask for a password or
/// passphrase fails fast instead of hanging a headless daemon.
fn askpass_disabled() -> AskpassEnv {
    AskpassEnv {
        script_path: "/bin/false".into(),
        socket_path: "/dev/null".into(),
    }
}

/// Execute a run. Log lines stream into `log_tx` (for SSE tails) as
/// they happen and are captured (capped) into the returned record.
pub async fn execute(
    state_dir: &Path,
    watch: &WatchConfig,
    notify_cfg: &NotifyConfig,
    plan: RunPlan,
    log_tx: &broadcast::Sender<String>,
    cancel_rx: watch::Receiver<bool>,
) -> RunRecord {
    let mut record = RunRecord {
        id: plan.run_id,
        rev: plan.rev.clone(),
        trigger: plan.trigger.clone(),
        started: now_unix(),
        finished: None,
        hosts: Vec::new(),
        log: Vec::new(),
    };
    let log = |record: &mut RunRecord, line: String| {
        let _ = log_tx.send(line.clone());
        tracing::info!(watch = %watch.name, "{line}");
        if record.log.len() < MAX_RUN_LOG {
            record.log.push(line);
        }
    };

    let short = &plan.rev[..plan.rev.len().min(12)];
    // Seam between runs — without it, consecutive runs in the tail
    // read as one continuous stream.
    log(
        &mut record,
        format!("[{}] ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━", watch.name),
    );
    log(
        &mut record,
        format!(
            "[{}] run #{} ({}): deploying {} to {} host(s)",
            watch.name,
            plan.run_id,
            plan.trigger,
            short,
            plan.hosts.len()
        ),
    );

    // Checkout + discovery happen once per run, not per host.
    let setup = async {
        let dir = crate::gitwatch::ensure_checkout(state_dir, watch, &plan.rev).await?;
        let flake_ref = dir
            .to_str()
            .ok_or_else(|| anyhow!("clone path is not valid UTF-8"))?
            .to_string();
        let nodes = flake::discover(&flake_ref)
            .await
            .with_context(|| format!("discovering deploy.nodes in {flake_ref}"))?;
        Ok::<_, anyhow::Error>((flake_ref, nodes))
    };
    let (flake_ref, nodes) = match setup.await {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("run setup failed: {e:#}");
            log(&mut record, format!("[{}] {msg}", watch.name));
            for host in &plan.hosts {
                record.hosts.push(HostRun {
                    host: host.name.clone(),
                    outcome: Outcome::Failed,
                    message: Some(msg.clone()),
                    target: None,
                    toplevels: Default::default(),
                    reboot_pending: None,
                });
                notify::dispatch(
                    notify_cfg,
                    Event::new(
                        EventKind::Failure,
                        &watch.name,
                        Some(&host.name),
                        &plan.rev,
                        msg.clone(),
                    ),
                );
            }
            record.finished = Some(now_unix());
            return record;
        }
    };

    let mut cancelled = false;
    for ph in &plan.hosts {
        let host = &ph.name;
        // Cancelled between hosts (or before the first): everything
        // not yet started is parked at this revision too — "stop this
        // deploy" must not quietly resume at the next poll.
        if cancelled || *cancel_rx.borrow() {
            record.hosts.push(HostRun {
                host: host.clone(),
                outcome: Outcome::Cancelled,
                message: Some("run cancelled before this host started".into()),
                target: None,
                toplevels: Default::default(),
                reboot_pending: None,
            });
            continue;
        }
        let outcome = deploy_host(
            watch,
            &flake_ref,
            &nodes,
            ph,
            &plan.rev,
            notify_cfg,
            cancel_rx.clone(),
            |line| log(&mut record, line),
        )
        .await;
        match outcome {
            Ok(DeployOutcome::Adopted { toplevels }) => {
                log(
                    &mut record,
                    format!(
                        "[{}] {host}: already running {short} — adopted without deploying",
                        watch.name
                    ),
                );
                record.hosts.push(HostRun {
                    host: host.clone(),
                    outcome: Outcome::Adopted,
                    message: None,
                    target: None,
                    toplevels,
                    reboot_pending: None,
                });
            }
            Ok(DeployOutcome::Held { message }) => {
                log(
                    &mut record,
                    format!(
                        "[{}] {host}: HELD — {message} (deptui-agent approve {host} lets the next round deploy it)",
                        watch.name
                    ),
                );
                record.hosts.push(HostRun {
                    host: host.clone(),
                    outcome: Outcome::Held,
                    message: Some(message.clone()),
                    target: None,
                    toplevels: Default::default(),
                    reboot_pending: None,
                });
                notify::dispatch(
                    notify_cfg,
                    Event::new(EventKind::Held, &watch.name, Some(host), &plan.rev, message),
                );
            }
            Ok(DeployOutcome::Cancelled) => {
                cancelled = true;
                log(
                    &mut record,
                    format!("[{}] {host}: cancelled by user", watch.name),
                );
                // Deliberate user action — parked, but no failure
                // notification spam.
                record.hosts.push(HostRun {
                    host: host.clone(),
                    outcome: Outcome::Cancelled,
                    message: Some("cancelled by user".into()),
                    target: None,
                    toplevels: Default::default(),
                    reboot_pending: None,
                });
            }
            Ok(DeployOutcome::Offline {
                target,
                message,
                kind,
            }) => {
                let u = Unreachable {
                    kind,
                    message: message.clone(),
                };
                if kind == OfflineKind::Down {
                    log(
                        &mut record,
                        format!(
                            "[{}] {host}: offline ({target}) — {message}; update pending \
                             until it answers",
                            watch.name
                        ),
                    );
                } else {
                    // The host is up; only a human can fix a lockout or
                    // a hung sshd. Same pending path as offline (the
                    // recheck deploys the moment ssh works), but it
                    // must not read as a sleeping host — and it
                    // notifies.
                    log(
                        &mut record,
                        format!(
                            "[{}] {host}: {} ({target}) — {message}; update pending \
                             until the agent can log in",
                            watch.name,
                            u.label()
                        ),
                    );
                    notify::dispatch(
                        notify_cfg,
                        Event::new(
                            EventKind::Unreachable,
                            &watch.name,
                            Some(host),
                            &plan.rev,
                            format!("{} ({target}): {message}", u.label()),
                        ),
                    );
                }
                record.hosts.push(HostRun {
                    host: host.clone(),
                    outcome: kind.outcome(),
                    message: Some(message),
                    target: Some(target),
                    toplevels: Default::default(),
                    reboot_pending: None,
                });
            }
            Ok(DeployOutcome::Deployed {
                toplevels,
                reboot_pending,
            }) => {
                log(
                    &mut record,
                    match &reboot_pending {
                        Some(entry) => format!(
                            "[{}] {host}: deployed {short} as the next boot entry ({}) — \
                             reboot the host to run it",
                            watch.name,
                            short_store(entry)
                        ),
                        None => format!("[{}] {host}: deployed {short}", watch.name),
                    },
                );
                record.hosts.push(HostRun {
                    host: host.clone(),
                    outcome: Outcome::Ok,
                    message: None,
                    target: None,
                    toplevels,
                    reboot_pending: reboot_pending.clone(),
                });
                notify::dispatch(
                    notify_cfg,
                    Event::new(
                        EventKind::Success,
                        &watch.name,
                        Some(host),
                        &plan.rev,
                        if reboot_pending.is_some() {
                            format!(
                                "{host} deployed {short} as its next boot entry — reboot pending"
                            )
                        } else {
                            format!("{host} deployed {short}")
                        },
                    ),
                );
            }
            Err(e) => {
                let msg = format!("{e:#}");
                log(
                    &mut record,
                    format!("[{}] {host}: FAILED — {msg}", watch.name),
                );
                record.hosts.push(HostRun {
                    host: host.clone(),
                    outcome: Outcome::Failed,
                    message: Some(msg.clone()),
                    target: None,
                    toplevels: Default::default(),
                    reboot_pending: None,
                });
                notify::dispatch(
                    notify_cfg,
                    Event::new(EventKind::Failure, &watch.name, Some(host), &plan.rev, msg),
                );
            }
        }
    }

    record.finished = Some(now_unix());
    let summary = summarize_outcomes(&record.hosts);
    log(
        &mut record,
        format!("[{}] run #{} finished: {summary}", watch.name, plan.run_id),
    );
    record
}

#[allow(clippy::too_many_arguments)]
async fn deploy_host(
    watch: &WatchConfig,
    flake_ref: &str,
    nodes: &[flake::Node],
    ph: &PlanHost,
    rev: &str,
    notify_cfg: &NotifyConfig,
    mut cancel_rx: watch::Receiver<bool>,
    mut log: impl FnMut(String),
) -> Result<DeployOutcome> {
    let host = &ph.name;
    let adopt = ph.adopt;
    let hc = watch
        .hosts
        .get(host)
        .ok_or_else(|| anyhow!("host `{host}` is not configured in watch `{}`", watch.name))?;
    let node = nodes.iter().find(|n| &n.name == host).ok_or_else(|| {
        anyhow!(
            "node `{host}` not found in deploy.nodes at {}",
            &rev[..rev.len().min(12)]
        )
    })?;

    // Offline catch-up: probe before deploying so a sleeping host is a
    // pending update, not a parked failure. With catch_up off the
    // deploy is attempted regardless and a dead host fails normally.
    if hc.catch_up() {
        let override_ = hc.ssh_override();
        let target = build_ssh_target(node, "system", &override_);
        if let Err(u) = check_reachable(&target, &override_).await {
            return Ok(DeployOutcome::Offline {
                target,
                message: u.message,
                kind: u.kind,
            });
        }
    }

    if is_self_target(&local_hostname(), &node.hostname) {
        log(format!(
            "[{host}] note: this deploy targets the agent's own host — if it changes \
             deptui-agent.service and the module's restartOnUpdate is enabled, the \
             activation will stop this agent mid-deploy"
        ));
    }

    // The profiles this host config actually manages — shared by the
    // first-encounter probe, the drift guard, and the post-deploy
    // read-back that arms it.
    let profiles: Vec<String> = node
        .ordered_profiles()
        .into_iter()
        .filter(|p| {
            match hc
                .profile_sel()
                .unwrap_or(deptui_core::deploy::ProfileSel::All)
            {
                deptui_core::deploy::ProfileSel::All => true,
                deptui_core::deploy::ProfileSel::System => p == "system",
                deptui_core::deploy::ProfileSel::Home => p == "home",
            }
        })
        .collect();

    // First encounter (unless the host opted into bootstrap deploys):
    // probe instead of deploying. A fresh agent state says nothing
    // about the *host* — it may already run this revision (adopt), or
    // something newer the repo hasn't caught up with (hold; a blind
    // deploy here is a rollback).
    if adopt && !hc.bootstrap_deploys() {
        let override_ = hc.ssh_override();
        let askpass = askpass_disabled();
        let mut toplevels = std::collections::BTreeMap::new();
        for profile in &profiles {
            match deptui_core::host::check_profile_up_to_date(
                flake_ref, node, profile, &override_, &askpass,
            )
            .await
            {
                Ok(check) if check.up_to_date => {
                    if !check.remote_path.is_empty() {
                        toplevels.insert(profile.clone(), check.remote_path.clone());
                    }
                }
                Ok(check) => {
                    let what = if check.not_deployed {
                        format!("profile `{profile}` has never been deployed there")
                    } else {
                        format!("profile `{profile}` differs from the watched revision")
                    };
                    return Ok(DeployOutcome::Held { message: what });
                }
                Err(e) => {
                    return Ok(DeployOutcome::Held {
                        message: format!("first-encounter probe failed: {e:#}"),
                    });
                }
            }
        }
        // All-or-nothing: a partial baseline would false-hold the
        // profile it missed at the next round.
        if toplevels.len() != profiles.len() {
            toplevels.clear();
        }
        return Ok(DeployOutcome::Adopted { toplevels });
    }

    // Boot override, decided before the drift guard because it changes
    // what the guard reads. `boot-next` asks for one round of it; a boot
    // entry an earlier round installed keeps it until the host is seen
    // booted into that entry (or into whatever its system profile now
    // names — a human may have deployed and rebooted meanwhile).
    let mut boot_reason: Option<String> = None;
    let mut pending_boot: Option<BootState> = None;
    if let Some(entry) = &ph.reboot_pending {
        let override_ = hc.ssh_override();
        match deptui_core::host::read_remote_boot_state(node, &override_, &askpass_disabled()).await
        {
            Ok(b) if has_booted(&b, entry) => log(format!(
                "[{host}] booted into {} — the pending reboot is done",
                short_store(entry)
            )),
            Ok(b) => {
                boot_reason = Some(format!(
                    "boot entry {} is not running yet (booted: {})",
                    short_store(entry),
                    b.booted.as_deref().map(short_store).unwrap_or("unknown")
                ));
                pending_boot = Some(b);
            }
            // Unknown is not "rebooted": switching into a loaded
            // module that may not match is the failure this exists for.
            Err(e) => {
                boot_reason = Some(format!(
                    "couldn't read the host's boot state ({e:#}), so a reboot may still be pending"
                ))
            }
        }
    }
    if ph.boot_next && boot_reason.is_none() {
        boot_reason = Some("boot-next is set".into());
    }
    if boot_reason.is_some() && !profiles.iter().any(|p| p == "system") {
        log(format!(
            "[{host}] note: boot override ignored — this watch deploys no system profile"
        ));
        boot_reason = None;
    }

    // Drift guard: the agent only overwrites what it put there. Each
    // recorded profile path is compared against what the host runs
    // right now; a mismatch means someone changed the host out-of-band
    // since our last deploy — hold and protect it, unless the running
    // generation's `configurationRevision` is in the watched history
    // (a manual deploy of committed work is legitimate; uncommitted or
    // other-branch WIP is exactly what must not be overwritten).
    // Approval and `drift_guard = false` arrive here with an empty map.
    // While a reboot is pending the agent's last system deploy is the
    // boot entry, not the running generation, so that is what it reads.
    if hc.drift_guard() && !ph.recorded_toplevels.is_empty() {
        let override_ = hc.ssh_override();
        let askpass = askpass_disabled();
        for (profile, recorded) in &ph.recorded_toplevels {
            let read = match (profile.as_str(), &pending_boot) {
                ("system", Some(b)) => Ok(b.profile.clone()),
                _ => {
                    deptui_core::host::read_remote_profile_path(node, profile, &override_, &askpass)
                        .await
                }
            };
            let current = match read {
                Ok(Some(p)) => p,
                Ok(None) => {
                    return Ok(DeployOutcome::Held {
                        message: format!(
                            "profile `{profile}` is no longer deployed on the host \
                             (the agent last left {})",
                            short_store(recorded)
                        ),
                    });
                }
                Err(e) => {
                    return Ok(DeployOutcome::Held {
                        message: format!("drift-guard probe failed: {e:#}"),
                    });
                }
            };
            if current == *recorded {
                continue;
            }
            // The escape hatch. One generation, one blessing: an
            // in-history rev covers the whole host, so stop checking.
            if let Ok(Some(running_rev)) =
                deptui_core::host::read_remote_configuration_rev(node, &override_, &askpass).await
            {
                if crate::gitwatch::is_ancestor(Path::new(flake_ref), &running_rev, rev).await {
                    log(format!(
                        "[{host}] note: host was deployed out-of-band to {} — that commit is \
                         in the watched history, updating over it",
                        &running_rev[..running_rev.len().min(12)]
                    ));
                    break;
                }
            }
            return Ok(DeployOutcome::Held {
                message: format!(
                    "profile `{profile}` changed on the host since the agent's last deploy \
                     (running {}, agent left {}) — protecting possible work in progress",
                    short_store(&current),
                    short_store(recorded),
                ),
            });
        }
    }

    notify::dispatch(
        notify_cfg,
        Event::new(
            EventKind::Start,
            &watch.name,
            Some(host),
            rev,
            format!("deploying {host}"),
        ),
    );

    let selected = hc.profile_sel()?;
    let configured = hc.deploy_mode()?;
    let steps = deploy_steps(
        selected,
        configured,
        boot_reason.is_some(),
        profiles.iter().any(|p| p == "home"),
    );
    if let Some(why) = &boot_reason {
        log(format!(
            "[{host}] deploying the system profile with --boot: {why}"
        ));
    }
    let make_req = |profile: ProfileSel, mode: Mode| DeployRequest {
        flake: flake_ref.to_string(),
        node: host.to_string(),
        profile,
        mode,
        toggles: hc.toggles(),
        ssh_override: hc.ssh_override(),
        askpass: askpass_disabled(),
        profiles: node
            .ordered_profiles()
            .into_iter()
            .map(|name| {
                let user = node.profiles.get(&name).and_then(|p| p.user.clone());
                ProfileInfo { name, user }
            })
            .collect(),
        extra_build_args: hc.extra_build_args.clone(),
        seed: None,
        node_info: Some(node.clone()),
    };
    for (profile, mode) in &steps {
        match run_deploy(make_req(*profile, *mode), host, &mut cancel_rx, &mut log).await? {
            RunEnd::Done => {}
            RunEnd::Cancelled => return Ok(DeployOutcome::Cancelled),
        }
    }

    // Arm the drift guard: read back what activation left on the host.
    // All-or-nothing — a partial baseline would false-hold the profile
    // it missed next round. A system profile sent with `--boot` left a
    // boot entry, not a running generation: record that, and keep it
    // as the reboot to wait for unless the host already runs it.
    let system_booted = steps
        .iter()
        .any(|(p, m)| *m == Mode::Boot && *p != ProfileSel::Home)
        && profiles.iter().any(|p| p == "system");
    let override_ = hc.ssh_override();
    let askpass = askpass_disabled();
    let mut toplevels = std::collections::BTreeMap::new();
    let mut reboot_pending = None;
    for profile in &profiles {
        let read = if profile == "system" && system_booted {
            deptui_core::host::read_remote_boot_state(node, &override_, &askpass)
                .await
                .map(|b| {
                    if b.profile.is_some() && b.profile != b.booted {
                        reboot_pending = b.profile.clone();
                    }
                    b.profile
                })
        } else {
            deptui_core::host::read_remote_profile_path(node, profile, &override_, &askpass).await
        };
        match read {
            Ok(Some(p)) => {
                toplevels.insert(profile.clone(), p);
            }
            _ => {
                toplevels.clear();
                break;
            }
        }
    }
    if toplevels.is_empty() {
        log(format!(
            "[{host}] note: couldn't read the deployed profile paths back — \
             drift guard disarmed until the next successful deploy"
        ));
    }
    if system_booted && reboot_pending.is_none() && !toplevels.is_empty() {
        log(format!(
            "[{host}] note: the host already runs the boot entry it was given — no reboot pending"
        ));
    }
    Ok(DeployOutcome::Deployed {
        toplevels,
        reboot_pending,
    })
}

/// The host has booted the entry it was waiting on, or whatever its
/// system profile names now (a human deployed and rebooted meanwhile).
fn has_booted(b: &BootState, entry: &str) -> bool {
    match &b.booted {
        Some(booted) => booted == entry || b.profile.as_ref() == Some(booted),
        None => false,
    }
}

/// The deploy-rs invocations for one host: `(profile, mode)` in order.
/// `--boot`, from the host's `mode` or a boot override, applies to the
/// system profile only. deploy-rs's home-manager activation has no boot
/// action: under `--boot` it prints the activation script instead of
/// running it, so a home profile sent with the system would never be
/// activated. Home always switches.
fn deploy_steps(
    selected: ProfileSel,
    configured: Mode,
    boot_override: bool,
    has_home: bool,
) -> Vec<(ProfileSel, Mode)> {
    if !boot_override && configured != Mode::Boot {
        return vec![(selected, configured)];
    }
    match selected {
        ProfileSel::All if has_home => vec![
            (ProfileSel::System, Mode::Boot),
            (ProfileSel::Home, Mode::Switch),
        ],
        ProfileSel::All | ProfileSel::System => vec![(selected, Mode::Boot)],
        ProfileSel::Home => vec![(selected, Mode::Switch)],
    }
}

enum RunEnd {
    Done,
    Cancelled,
}

/// One deploy-rs invocation, streamed into the run log. A non-zero
/// exit is an error; a user cancel tears the process group down and
/// is reported as such.
async fn run_deploy(
    req: DeployRequest,
    host: &str,
    cancel_rx: &mut watch::Receiver<bool>,
    log: &mut impl FnMut(String),
) -> Result<RunEnd> {
    let mut handle = deploy::run(req, None);
    let mut exit: Option<i32> = None;
    let mut spawn_error: Option<String> = None;
    let mut user_cancelled = *cancel_rx.borrow();
    if user_cancelled {
        handle.cancel.cancel();
    }
    loop {
        tokio::select! {
            line = handle.rx.recv() => {
                let Some(line) = line else { break };
                match line {
                    LogLine::Stdout(s) | LogLine::Stderr(s) => log(format!("[{host}] {s}")),
                    LogLine::SudoPrompt(_) => {
                        // Headless: there is nobody to answer. Cancel the whole
                        // process group rather than letting the child hang.
                        log(format!(
                            "[{host}] remote sudo asked for a password — cancelling (agent deploys \
                             must be non-interactive)"
                        ));
                        handle.cancel.cancel();
                    }
                    LogLine::Exit(code) => exit = Some(code),
                    LogLine::Error(e) => spawn_error = Some(e),
                }
            }
            // User cancel: tear the process group down, then keep
            // draining — run_one still owns the child and finishes the
            // TERM → grace → KILL sequence before the channel closes.
            changed = cancel_rx.changed(), if !user_cancelled => {
                if changed.is_ok() && *cancel_rx.borrow() {
                    user_cancelled = true;
                    log(format!("[{host}] cancelling — signalling the deploy's process group"));
                    handle.cancel.cancel();
                }
            }
        }
    }
    if user_cancelled {
        return Ok(RunEnd::Cancelled);
    }
    if let Some(e) = spawn_error {
        return Err(anyhow!("deploy failed to run: {e}"));
    }
    match exit {
        Some(0) => Ok(RunEnd::Done),
        Some(code) => Err(anyhow!("deploy exited with code {code}")),
        None => Err(anyhow!("deploy ended without an exit status")),
    }
}

/// Store-path basename, for hold messages a human has to read.
fn short_store(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_summary_names_every_category() {
        let hr = |outcome: Outcome| HostRun {
            host: "h".into(),
            outcome,
            message: None,
            target: None,
            toplevels: Default::default(),
            reboot_pending: None,
        };
        assert_eq!(summarize_outcomes(&[]), "nothing to do");
        assert_eq!(summarize_outcomes(&[hr(Outcome::Held)]), "1 held");
        assert_eq!(
            summarize_outcomes(&[
                hr(Outcome::Ok),
                hr(Outcome::Ok),
                hr(Outcome::Offline),
                hr(Outcome::Failed)
            ]),
            "2 ok, 1 offline, 1 failed"
        );
        assert_eq!(summarize_outcomes(&[hr(Outcome::Denied)]), "1 denied");
        assert_eq!(summarize_outcomes(&[hr(Outcome::Stalled)]), "1 stalled");
    }

    #[test]
    fn miss_kinds_are_told_apart() {
        use OfflineKind::*;
        assert_eq!(
            classify_miss(
                "cyberfighter@vm-gameserver-nix: Permission denied (publickey,keyboard-interactive)."
            ),
            Denied
        );
        assert_eq!(classify_miss("Host key verification failed."), Denied);
        assert_eq!(
            classify_miss("Received disconnect from 10.0.0.2: Too many authentication failures"),
            Denied
        );
        // Printed only after the TCP connect succeeded: up, but hung.
        assert_eq!(
            classify_miss(
                "Connection timed out during banner exchange; Connection to 192.168.101.62 port 22 timed out"
            ),
            Stalled
        );
        assert_eq!(
            classify_miss("kex_exchange_identification: Connection closed by remote host"),
            Stalled
        );
        assert_eq!(
            classify_miss("ssh: Could not resolve hostname simple-vm: Name or service not known"),
            Down
        );
        assert_eq!(
            classify_miss("ssh: connect to host web.lan port 22: Connection refused"),
            Down
        );
        assert_eq!(
            classify_miss("ssh: connect to host web.lan port 22: No route to host"),
            Down
        );
        // A plain connect timeout is not a banner timeout.
        assert_eq!(
            classify_miss("ssh: connect to host 10.0.0.2 port 22: Connection timed out"),
            Down
        );
        assert_eq!(classify_miss("ssh probe timed out"), Down);
        assert_eq!(classify_miss(""), Down);
        let u = Unreachable {
            kind: Denied,
            message: "root@web: Permission denied (publickey).".into(),
        };
        assert!(u.headline().starts_with("SSH DENIED"));
        assert_eq!(u.label(), "ssh denied");
        assert_eq!(u.to_string(), "root@web: Permission denied (publickey).");
        assert!(Unreachable {
            kind: Stalled,
            message: String::new()
        }
        .headline()
        .starts_with("SSH UNRESPONSIVE"));
    }

    #[test]
    fn stderr_is_one_line() {
        // The live case: CRLF between two sentences rendered as
        // "…banner exchangeConnection to…" in the status row.
        assert_eq!(
            tidy_stderr(
                b"Connection timed out during banner exchange\r\nConnection to 192.168.101.62 port 22 timed out\r\n"
            ),
            "Connection timed out during banner exchange; Connection to 192.168.101.62 port 22 timed out"
        );
        assert_eq!(tidy_stderr(b"  \n\n"), "");
        assert_eq!(tidy_stderr(b"one\n\n  two  \n"), "one; two");
    }

    #[test]
    fn boot_goes_to_the_system_profile_and_home_switches() {
        use Mode::{Boot, Switch};
        use ProfileSel::{All, Home, System};
        // No override: one invocation, as configured.
        assert_eq!(deploy_steps(All, Switch, false, true), [(All, Switch)]);
        // system+home: system boots, home still switches (home-manager
        // has no boot action and would otherwise never activate).
        assert_eq!(
            deploy_steps(All, Switch, true, true),
            [(System, Boot), (Home, Switch)]
        );
        // A node with no home profile needs no split.
        assert_eq!(deploy_steps(All, Switch, true, false), [(All, Boot)]);
        assert_eq!(deploy_steps(System, Switch, true, true), [(System, Boot)]);
        // Nothing to boot in a home-only watch.
        assert_eq!(deploy_steps(Home, Switch, true, true), [(Home, Switch)]);
        // `mode = "boot"` splits the same way, override or not: its home
        // profile used to go out with --boot and was never activated.
        for over in [false, true] {
            assert_eq!(
                deploy_steps(All, Boot, over, true),
                [(System, Boot), (Home, Switch)]
            );
            assert_eq!(deploy_steps(All, Boot, over, false), [(All, Boot)]);
            assert_eq!(deploy_steps(Home, Boot, over, true), [(Home, Switch)]);
        }
    }

    #[test]
    fn reboot_is_done_when_the_entry_or_the_profile_is_booted() {
        let b = |profile: Option<&str>, booted: Option<&str>| BootState {
            profile: profile.map(str::to_string),
            booted: booted.map(str::to_string),
        };
        let entry = "/nix/store/new";
        assert!(has_booted(&b(Some(entry), Some(entry)), entry));
        // Deployed and rebooted by hand onto something newer.
        assert!(has_booted(
            &b(Some("/nix/store/newer"), Some("/nix/store/newer")),
            entry
        ));
        // Still on the old generation.
        assert!(!has_booted(&b(Some(entry), Some("/nix/store/old")), entry));
        // Unknown is not done.
        assert!(!has_booted(&b(Some(entry), None), entry));
    }

    #[test]
    fn self_target_detection() {
        assert!(is_self_target("ryzn-server", "ryzn-server"));
        assert!(is_self_target("ryzn-server", "ryzn-server.lan"));
        assert!(is_self_target("ryzn-server", "localhost"));
        assert!(!is_self_target("ryzn-server", "web.lan"));
        assert!(!is_self_target("", "web"));
    }

    #[test]
    fn local_hostname_is_nonempty_here() {
        assert!(!local_hostname().is_empty());
    }
}
