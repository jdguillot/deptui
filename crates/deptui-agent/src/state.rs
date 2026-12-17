//! Persistent agent state: cache-plus-runtime-state in one JSON file.
//!
//! Deletable at worst cost of one redundant re-deploy check. Pause
//! flags live here (not in config) so they survive restarts and work
//! even when the config is NixOS-managed and read-only. Written
//! atomically (tmp + rename) so a crash mid-write can't truncate it.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use deptui_core::agentwire::{OfflineKind, Outcome};
use serde::{Deserialize, Serialize};

/// Bump when the layout changes incompatibly; older files are discarded
/// with a warning rather than misread.
const SCHEMA: u32 = 1;
/// Runs kept per watch.
pub const MAX_HISTORY: usize = 50;
/// Log lines kept per run — matches the TUI's job-log cap.
pub const MAX_RUN_LOG: usize = 2000;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AgentState {
    #[serde(default)]
    pub schema: u32,
    /// Global pause: no automatic deploys at all.
    #[serde(default)]
    pub paused: bool,
    /// Monotonic run id source.
    #[serde(default)]
    pub next_run_id: u64,
    #[serde(default)]
    pub watches: BTreeMap<String, WatchState>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct WatchState {
    #[serde(default)]
    pub paused: bool,
    /// Commit the watched ref pointed at when we last looked.
    #[serde(default)]
    pub last_seen: Option<String>,
    #[serde(default)]
    pub hosts: BTreeMap<String, HostState>,
    /// Most recent runs, newest last.
    #[serde(default)]
    pub history: VecDeque<RunRecord>,
}

/// Why a configured host sits out a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Paused,
    /// Already running this revision.
    AlreadyDeployed,
    /// Failed or cancelled at this revision, and not approved.
    Parked,
    /// Held at this revision, and not approved.
    Held,
}

impl SkipReason {
    /// The "needs no deploys — host: why" text a kick reports.
    pub fn explain(self) -> &'static str {
        match self {
            Self::Paused => "paused",
            Self::AlreadyDeployed => "already deployed",
            Self::Parked => "parked at this revision (approve, or push a new commit)",
            Self::Held => "held (approve to let the next round deploy)",
        }
    }
}

/// Who a round deploys and why the rest sit it out.
#[derive(Debug, Default)]
pub struct RoundPlan {
    pub run: Vec<crate::runner::PlanHost>,
    pub skipped: Vec<(String, SkipReason)>,
}

impl WatchState {
    /// The one eligibility rule for a round at `rev`, shared by the
    /// daemon and the oneshot `check`. Watch- and agent-level pause are
    /// the caller's gate; this decides per host.
    pub fn plan_round<'a>(
        &self,
        hosts: impl IntoIterator<Item = &'a String>,
        rev: &str,
    ) -> RoundPlan {
        let mut plan = RoundPlan::default();
        for name in hosts {
            let default = HostState::default();
            let hs = self.hosts.get(name).unwrap_or(&default);
            match hs.round_entry(name, rev) {
                Ok(p) => plan.run.push(p),
                Err(why) => plan.skipped.push((name.clone(), why)),
            }
        }
        plan
    }

    /// Fold a finished run's per-host outcomes into standing state.
    pub fn record_round(&mut self, record: &RunRecord) {
        let time = record.finished.unwrap_or_else(now_unix);
        for hr in &record.hosts {
            self.hosts
                .entry(hr.host.clone())
                .or_default()
                .apply_outcome(hr, &record.rev, time);
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct HostState {
    #[serde(default)]
    pub paused: bool,
    /// Last successfully deployed revision.
    #[serde(default)]
    pub deployed: Option<Stamp>,
    /// Set when the last deploy of this host failed; cleared by the next
    /// success, and by a later round that leaves the host *pending*
    /// (offline/denied) — that round is by definition a newer
    /// revision or an approval, either of which ends the park, and a
    /// stale "failed at R" next to "pending at S" left the user unable
    /// to tell which one was current.
    #[serde(default)]
    pub failed: Option<FailStamp>,
    /// What ssh last said when it could not get in: set by the startup
    /// probe, by an offline/denied run outcome, and by a recheck that
    /// still fails; cleared by a recheck that answers and by any
    /// successful deploy. Never stale next to a fresh `deployed`.
    #[serde(default)]
    pub unreachable: Option<String>,
    /// The human's standing ok for a held/unadopted host: at the next
    /// update round the agent may deploy — accepting that this moves
    /// the host off whatever generation was made outside the watched
    /// repo. Consumed by the first successful deploy; revocable until
    /// then.
    #[serde(default)]
    pub approved: bool,
    /// First-encounter hold: the agent found this host running
    /// something *other* than the watched revision and refused to
    /// deploy over it. Cleared by a successful deploy (force or
    /// bootstrap) or a later equality adoption.
    #[serde(default)]
    pub held: Option<Stamp>,
    /// Set when the pre-deploy probe could not get in and `catch_up`
    /// is on: the update is pending, the daemon re-probes `target` at
    /// the watch's `offline_recheck` cadence and deploys the moment the
    /// host lets it in. Cleared by any later success or real failure.
    #[serde(default)]
    pub offline: Option<OfflineStamp>,
    /// What the agent's last successful deploy left on the host, per
    /// profile (remote store path read back after activation). The
    /// drift guard compares against this before the next deploy; an
    /// out-of-band change holds instead of overwriting. Empty = guard
    /// disarmed (pre-guard state files, or the read-back failed) —
    /// re-armed by the next successful deploy.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deployed_toplevels: BTreeMap<String, String>,
    /// Set by `boot-next`: the next deploy of this host installs a boot
    /// entry instead of switching, for a change `switch` cannot apply
    /// to the running system (an out-of-tree driver against its loaded
    /// module). Consumed by the first successful deploy; failures keep
    /// it, since the change it was set for is still coming.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub boot_next: bool,
    /// The system store path a `--boot` deploy installed and the host
    /// has not booted yet. While set, every deploy uses `--boot`: the
    /// old generation is still the one running, so a later `switch`
    /// fails for the same reason the first one would have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reboot_pending: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stamp {
    pub rev: String,
    pub time: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineStamp {
    pub rev: String,
    pub time: u64,
    /// Resolved `user@host` ssh target, stored so rechecks don't need a
    /// clone + discovery round-trip.
    pub target: String,
    /// Down, or answered-and-refused, or answered-and-hung. Same
    /// pending machinery for all three, different story for the
    /// human: only `Down` resolves itself.
    #[serde(default)]
    pub kind: OfflineKind,
}

impl HostState {
    /// This host's part in a round at `rev`: what to run, or why not.
    fn round_entry(&self, name: &str, rev: &str) -> Result<crate::runner::PlanHost, SkipReason> {
        let at = |s: Option<&str>| s == Some(rev);
        if self.paused {
            return Err(SkipReason::Paused);
        }
        if at(self.deployed.as_ref().map(|s| s.rev.as_str())) {
            return Err(SkipReason::AlreadyDeployed);
        }
        // No same-commit retry: a host that failed (or was cancelled)
        // at this revision waits for a new one — unless the human
        // approved, which buys exactly one more round (consumed by
        // that round's outcome, so a persistent failure can't
        // retry-storm). Without this, a host cancelled at the tip
        // revision was stuck: approve did nothing.
        if !self.approved && at(self.failed.as_ref().map(|s| s.rev.as_str())) {
            return Err(SkipReason::Parked);
        }
        // Held at this revision: a *new* revision re-probes (the host
        // may have caught up), the same one waits for the approval.
        if !self.approved && at(self.held.as_ref().map(|s| s.rev.as_str())) {
            return Err(SkipReason::Held);
        }
        Ok(crate::runner::PlanHost {
            name: name.to_string(),
            // Unadopted = never successfully deployed by this agent. A
            // past failure or cancel does NOT count as adoption —
            // losing hold protection over a cancelled rollback attempt
            // would be exactly backwards. An approval turns the
            // probe-and-hold into a real deploy.
            adopt: !self.approved && self.deployed.is_none(),
            // Approval bypasses the drift guard the same way it
            // bypasses the holds: empty baseline = guard off for the
            // one round the approval buys.
            recorded_toplevels: if self.approved {
                Default::default()
            } else {
                self.deployed_toplevels.clone()
            },
            boot_next: self.boot_next,
            reboot_pending: self.reboot_pending.clone(),
        })
    }

    /// What a deploy and an adoption both establish: the host runs
    /// `rev`, and every park, hold and pending stamp is history.
    fn apply_success(&mut self, hr: &HostRun, rev: &str, time: u64) {
        self.deployed = Some(Stamp {
            rev: rev.to_string(),
            time,
        });
        self.failed = None;
        self.offline = None;
        self.held = None;
        // We just got in; whatever ssh said before is history.
        self.unreachable = None;
        // The ok was for this update; consumed.
        self.approved = false;
        self.deployed_toplevels = hr.toplevels.clone();
    }

    /// Fold one run outcome into the host's standing state. The single
    /// place the daemon and the oneshot `check` agree on what a
    /// success clears, what a failure parks, and what a pending round
    /// supersedes.
    pub fn apply_outcome(&mut self, hr: &HostRun, rev: &str, time: u64) {
        match hr.outcome {
            Outcome::Ok => {
                // A deploy either installed a boot entry (pending until
                // the host boots it) or switched, which the runner only
                // does once nothing is pending.
                self.reboot_pending = hr.reboot_pending.clone();
                self.boot_next = false;
                self.apply_success(hr, rev, time);
            }
            // Nothing was pushed: the boot flags describe the host's
            // next real deploy and stand.
            Outcome::Adopted => self.apply_success(hr, rev, time),
            Outcome::Held => {
                self.held = Some(Stamp {
                    rev: rev.to_string(),
                    time,
                });
            }
            Outcome::Failed => {
                self.failed = Some(FailStamp {
                    rev: rev.to_string(),
                    time,
                    message: hr.message.clone().unwrap_or_default(),
                    cancelled: Some(false),
                });
                self.offline = None;
                // The approval bought this round; a standing ok
                // surviving a failure would retry every poll.
                self.approved = false;
            }
            Outcome::Offline | Outcome::Denied | Outcome::Stalled => {
                self.offline = Some(OfflineStamp {
                    rev: rev.to_string(),
                    time,
                    target: hr.target.clone().unwrap_or_default(),
                    kind: hr.outcome.pending_kind().unwrap_or_default(),
                });
                // Reaching this round means the park at the older
                // revision is over (see `failed`).
                self.failed = None;
                self.unreachable = hr.message.clone();
            }
            // A cancel parks the host exactly like a failure — the run
            // must not quietly resume at the next poll — but the
            // message tells the user it was their call.
            Outcome::Cancelled => {
                self.failed = Some(FailStamp {
                    rev: rev.to_string(),
                    time,
                    message: hr.message.clone().unwrap_or_else(|| "cancelled".into()),
                    cancelled: Some(true),
                });
                self.offline = None;
                self.approved = false;
            }
            // A newer agent's outcome: leave the standing state alone.
            Outcome::Unknown => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailStamp {
    pub rev: String,
    pub time: u64,
    pub message: String,
    /// The park was the user's cancel. `None` in state files written
    /// before 0.19.3; the TUI falls back to the message for those.
    #[serde(default)]
    pub cancelled: Option<bool>,
}

/// One deploy run of a watch (one detected update, all its hosts).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: u64,
    pub rev: String,
    /// What started it: `"poll"`, `"kick"`, or `"deploy <host>"`.
    pub trigger: String,
    pub started: u64,
    #[serde(default)]
    pub finished: Option<u64>,
    #[serde(default)]
    pub hosts: Vec<HostRun>,
    /// Combined log of the whole run, capped at [`MAX_RUN_LOG`].
    #[serde(default)]
    pub log: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRun {
    pub host: String,
    pub outcome: Outcome,
    #[serde(default)]
    pub message: Option<String>,
    /// For the pending outcomes: the resolved ssh target, so the daemon can
    /// store it in [`OfflineStamp`] without re-resolving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// For [`Outcome::Ok`]/[`Outcome::Adopted`]: the remote profile paths the run left
    /// (or found) active, recorded into
    /// [`HostState::deployed_toplevels`]. Empty when the read-back
    /// failed — the guard disarms rather than holding on stale data.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub toplevels: BTreeMap<String, String>,
    /// For [`Outcome::Ok`]: the system store path this deploy installed
    /// as the next boot entry, when it ran with `--boot` — recorded into
    /// [`HostState::reboot_pending`]. `None` = it switched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reboot_pending: Option<String>,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl AgentState {
    pub fn watch_mut(&mut self, name: &str) -> &mut WatchState {
        self.watches.entry(name.to_string()).or_default()
    }

    pub fn take_run_id(&mut self) -> u64 {
        self.next_run_id += 1;
        self.next_run_id
    }

    /// Append a finished run, pruning history beyond [`MAX_HISTORY`].
    pub fn push_run(&mut self, watch: &str, record: RunRecord) {
        let w = self.watch_mut(watch);
        w.history.push_back(record);
        while w.history.len() > MAX_HISTORY {
            w.history.pop_front();
        }
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = state_path(dir);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    schema: SCHEMA,
                    ..Default::default()
                })
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        match serde_json::from_str::<AgentState>(&text) {
            Ok(mut s) if s.schema == SCHEMA => {
                s.drop_superseded_parks();
                Ok(s)
            }
            Ok(s) => {
                tracing::warn!(
                    "discarding state file with schema {} (expected {SCHEMA})",
                    s.schema
                );
                Ok(Self {
                    schema: SCHEMA,
                    ..Default::default()
                })
            }
            Err(e) => {
                tracing::warn!("discarding unreadable state file: {e}");
                Ok(Self {
                    schema: SCHEMA,
                    ..Default::default()
                })
            }
        }
    }

    /// A `failed` stamp next to a pending `offline` stamp is the older
    /// of the two: the pending round could only start because a newer
    /// revision arrived or the human approved. Files written before
    /// `apply_outcome` cleared it on the way in still carry both.
    fn drop_superseded_parks(&mut self) {
        for ws in self.watches.values_mut() {
            for hs in ws.hosts.values_mut() {
                if hs.offline.is_some() {
                    hs.failed = None;
                }
            }
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating state dir {}", dir.display()))?;
        let path = state_path(dir);
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self).context("serialising agent state")?;
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("renaming state file into place at {}", path.display()))?;
        Ok(())
    }
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(outcome: Outcome, message: Option<&str>) -> HostRun {
        HostRun {
            host: "web".into(),
            outcome,
            message: message.map(str::to_string),
            target: Some("root@web.lan".into()),
            toplevels: Default::default(),
            reboot_pending: None,
        }
    }

    fn stamp(rev: &str) -> Option<Stamp> {
        Some(Stamp {
            rev: rev.into(),
            time: 1,
        })
    }

    fn plan_one(hs: HostState, rev: &str) -> RoundPlan {
        let mut ws = WatchState::default();
        ws.hosts.insert("web".into(), hs);
        ws.plan_round([&"web".to_string()], rev)
    }

    #[test]
    fn plan_round_skips_with_a_reason() {
        let cases = [
            (
                HostState {
                    paused: true,
                    ..Default::default()
                },
                SkipReason::Paused,
            ),
            (
                HostState {
                    deployed: stamp("r1"),
                    ..Default::default()
                },
                SkipReason::AlreadyDeployed,
            ),
            (
                HostState {
                    failed: Some(FailStamp {
                        rev: "r1".into(),
                        time: 1,
                        message: "boom".into(),
                        cancelled: None,
                    }),
                    ..Default::default()
                },
                SkipReason::Parked,
            ),
            (
                HostState {
                    held: stamp("r1"),
                    ..Default::default()
                },
                SkipReason::Held,
            ),
        ];
        for (hs, why) in cases {
            let plan = plan_one(hs, "r1");
            assert!(plan.run.is_empty());
            assert_eq!(plan.skipped, vec![("web".to_string(), why)]);
        }
    }

    #[test]
    fn plan_round_unknown_host_adopts() {
        let ws = WatchState::default();
        let plan = ws.plan_round([&"new".to_string()], "r1");
        assert!(plan.skipped.is_empty());
        assert_eq!(plan.run.len(), 1);
        assert!(plan.run[0].adopt, "never deployed by us: must adopt");
    }

    #[test]
    fn plan_round_new_revision_re_probes_park_and_hold() {
        let hs = HostState {
            held: stamp("r1"),
            failed: Some(FailStamp {
                rev: "r1".into(),
                time: 1,
                message: String::new(),
                cancelled: None,
            }),
            ..Default::default()
        };
        let plan = plan_one(hs, "r2");
        assert_eq!(plan.run.len(), 1);
    }

    #[test]
    fn approval_buys_one_round_past_park_and_hold_and_disarms_guard() {
        let mut toplevels = BTreeMap::new();
        toplevels.insert("system".into(), "/nix/store/x".into());
        for hs in [
            HostState {
                held: stamp("r1"),
                ..Default::default()
            },
            HostState {
                deployed: stamp("r0"),
                failed: Some(FailStamp {
                    rev: "r1".into(),
                    time: 1,
                    message: "cancelled".into(),
                    cancelled: None,
                }),
                deployed_toplevels: toplevels.clone(),
                ..Default::default()
            },
        ] {
            let plan = plan_one(
                HostState {
                    approved: true,
                    ..hs
                },
                "r1",
            );
            assert_eq!(plan.run.len(), 1, "approval must let the host run");
            let p = &plan.run[0];
            assert!(!p.adopt, "approval turns adopt into a real deploy");
            assert!(
                p.recorded_toplevels.is_empty(),
                "approval disarms the drift guard"
            );
        }
    }

    #[test]
    fn boot_flags_ride_the_plan_and_follow_the_outcome() {
        let mut hs = HostState {
            deployed: stamp("r0"),
            boot_next: true,
            ..Default::default()
        };
        let plan = plan_one(hs.clone(), "r1");
        assert!(plan.run[0].boot_next);
        assert_eq!(plan.run[0].reboot_pending, None);

        // A failure keeps the request: the change it was set for is
        // still on its way.
        hs.apply_outcome(&run(Outcome::Failed, Some("boom")), "r1", 2);
        assert!(hs.boot_next);

        // The boot deploy consumes it and leaves the entry pending.
        let mut ok = run(Outcome::Ok, None);
        ok.reboot_pending = Some("/nix/store/new".into());
        hs.apply_outcome(&ok, "r2", 3);
        assert!(!hs.boot_next);
        assert_eq!(hs.reboot_pending.as_deref(), Some("/nix/store/new"));
        let plan = plan_one(hs.clone(), "r3");
        assert_eq!(
            plan.run[0].reboot_pending.as_deref(),
            Some("/nix/store/new")
        );

        // A failed round while pending keeps the entry pending.
        hs.apply_outcome(&run(Outcome::Failed, Some("boom")), "r3", 4);
        assert_eq!(hs.reboot_pending.as_deref(), Some("/nix/store/new"));

        // A switch (the runner only switches once the host booted the
        // entry) clears it.
        hs.apply_outcome(&run(Outcome::Ok, None), "r4", 5);
        assert_eq!(hs.reboot_pending, None);
    }

    #[test]
    fn adoption_leaves_the_boot_flags_for_the_next_real_deploy() {
        let mut hs = HostState {
            boot_next: true,
            reboot_pending: Some("/nix/store/new".into()),
            ..Default::default()
        };
        hs.apply_outcome(&run(Outcome::Adopted, None), "r1", 2);
        assert!(hs.boot_next);
        assert_eq!(hs.reboot_pending.as_deref(), Some("/nix/store/new"));
    }

    #[test]
    fn boot_flags_are_absent_from_the_file_until_set() {
        let text = serde_json::to_string(&HostState::default()).unwrap();
        assert!(!text.contains("boot_next") && !text.contains("reboot_pending"));
        // Files written before the flags existed still load.
        let old: HostState = serde_json::from_str(r#"{"paused":false}"#).unwrap();
        assert!(!old.boot_next && old.reboot_pending.is_none());
    }

    #[test]
    fn deployed_host_keeps_its_drift_baseline() {
        let mut toplevels = BTreeMap::new();
        toplevels.insert("system".into(), "/nix/store/x".into());
        let hs = HostState {
            deployed: stamp("r0"),
            deployed_toplevels: toplevels.clone(),
            ..Default::default()
        };
        let plan = plan_one(hs, "r1");
        assert!(!plan.run[0].adopt);
        assert_eq!(plan.run[0].recorded_toplevels, toplevels);
    }

    #[test]
    fn record_round_folds_every_host() {
        let mut ws = WatchState::default();
        let record = RunRecord {
            id: 1,
            rev: "r1".into(),
            trigger: "kick".into(),
            started: 1,
            finished: Some(5),
            hosts: vec![run(Outcome::Ok, None), {
                let mut r = run(Outcome::Held, None);
                r.host = "db".into();
                r
            }],
            log: vec![],
        };
        ws.record_round(&record);
        assert_eq!(ws.hosts["web"].deployed.as_ref().unwrap().rev, "r1");
        assert_eq!(ws.hosts["db"].held.as_ref().unwrap().time, 5);
    }

    #[test]
    fn pending_round_supersedes_older_park() {
        let mut hs = HostState::default();
        hs.apply_outcome(&run(Outcome::Failed, Some("boom")), "aaaa", 1);
        assert_eq!(hs.failed.as_ref().unwrap().rev, "aaaa");

        // A newer revision finds the host down: pending, park over.
        hs.apply_outcome(
            &run(Outcome::Offline, Some("Connection refused")),
            "bbbb",
            2,
        );
        assert!(hs.failed.is_none(), "stale failure survived: {hs:?}");
        let off = hs.offline.as_ref().unwrap();
        assert_eq!(off.rev, "bbbb");
        assert_eq!(off.kind, OfflineKind::Down);
        assert_eq!(hs.unreachable.as_deref(), Some("Connection refused"));

        // Locked out: same pending shape, flagged so it isn't drawn
        // as a sleeping host.
        hs.apply_outcome(
            &run(Outcome::Denied, Some("Permission denied (publickey)")),
            "bbbb",
            3,
        );
        assert_eq!(hs.offline.as_ref().unwrap().kind, OfflineKind::Denied);
        hs.apply_outcome(&run(Outcome::Stalled, Some("banner exchange")), "bbbb", 3);
        assert_eq!(hs.offline.as_ref().unwrap().kind, OfflineKind::Stalled);
        hs.apply_outcome(
            &run(Outcome::Denied, Some("Permission denied (publickey)")),
            "bbbb",
            3,
        );
        assert_eq!(
            hs.unreachable.as_deref(),
            Some("Permission denied (publickey)")
        );

        // A success clears every standing complaint, ssh's included.
        hs.apply_outcome(&run(Outcome::Ok, None), "bbbb", 4);
        assert!(hs.offline.is_none());
        assert!(hs.unreachable.is_none());
        assert_eq!(hs.deployed.as_ref().unwrap().rev, "bbbb");
    }

    #[test]
    fn failure_after_pending_parks_and_clears_pending() {
        let mut hs = HostState::default();
        hs.apply_outcome(&run(Outcome::Offline, Some("down")), "aaaa", 1);
        hs.apply_outcome(&run(Outcome::Failed, Some("boom")), "aaaa", 2);
        assert!(hs.offline.is_none());
        assert_eq!(hs.failed.as_ref().unwrap().message, "boom");
    }

    #[test]
    fn load_drops_park_superseded_by_pending() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = AgentState::load(dir.path()).unwrap();
        s.watch_mut("infra").hosts.insert(
            "web".into(),
            HostState {
                failed: Some(FailStamp {
                    rev: "aaaa".into(),
                    time: 1,
                    message: "boom".into(),
                    cancelled: None,
                }),
                offline: Some(OfflineStamp {
                    rev: "bbbb".into(),
                    time: 2,
                    target: "root@web.lan".into(),
                    kind: OfflineKind::Down,
                }),
                ..Default::default()
            },
        );
        s.save(dir.path()).unwrap();
        let s2 = AgentState::load(dir.path()).unwrap();
        let hs = &s2.watches["infra"].hosts["web"];
        assert!(hs.failed.is_none());
        assert_eq!(hs.offline.as_ref().unwrap().rev, "bbbb");
    }

    #[test]
    fn roundtrip_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = AgentState::load(dir.path()).unwrap();
        assert!(s.watches.is_empty());
        s.paused = true;
        s.watch_mut("infra").last_seen = Some("abc".into());
        s.watch_mut("infra").hosts.insert(
            "web".into(),
            HostState {
                deployed: Some(Stamp {
                    rev: "abc".into(),
                    time: 1,
                }),
                ..Default::default()
            },
        );
        s.save(dir.path()).unwrap();
        let s2 = AgentState::load(dir.path()).unwrap();
        assert!(s2.paused);
        assert_eq!(s2.watches["infra"].last_seen.as_deref(), Some("abc"));
        assert_eq!(
            s2.watches["infra"].hosts["web"]
                .deployed
                .as_ref()
                .unwrap()
                .rev,
            "abc"
        );
    }

    #[test]
    fn schema_mismatch_discards() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"schema": 999, "paused": true}"#,
        )
        .unwrap();
        let s = AgentState::load(dir.path()).unwrap();
        assert!(!s.paused, "stale-schema state must be discarded");
    }

    #[test]
    fn history_is_pruned() {
        let mut s = AgentState::default();
        for i in 0..(MAX_HISTORY as u64 + 7) {
            let id = s.take_run_id();
            s.push_run(
                "w",
                RunRecord {
                    id,
                    rev: format!("r{i}"),
                    trigger: "poll".into(),
                    started: i,
                    finished: Some(i),
                    hosts: vec![],
                    log: vec![],
                },
            );
        }
        let h = &s.watches["w"].history;
        assert_eq!(h.len(), MAX_HISTORY);
        assert_eq!(h.front().unwrap().rev, "r7");
    }
}
