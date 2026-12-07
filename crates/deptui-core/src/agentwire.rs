//! Wire types of the deptui-agent control API. Everything here is
//! `Serialize + Deserialize`: the agent speaks them as JSON on its
//! socket, and both `deptui-agent <verb> --json` and the TUI's remote
//! agent client parse them back. Living in core keeps the two sides of
//! the contract compiled from one definition.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStatus {
    pub version: String,
    /// Global pause flag.
    pub paused: bool,
    /// The agent's ssh public key (its default identity), when it has
    /// one — what you authorize on the targets. Serving it over the
    /// API means `deptui-agent pubkey` (and the TUI) report the
    /// DAEMON's identity, not the invoking user's.
    #[serde(default)]
    pub pubkey: Option<String>,
    pub watches: Vec<WatchStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchStatus {
    pub name: String,
    pub repo: String,
    /// `"branch main"` / `"tag prod"`.
    pub ref_label: String,
    pub paused: bool,
    /// Head of the watched ref at the last poll.
    #[serde(default)]
    pub last_seen: Option<String>,
    /// Unix time of the next scheduled poll, if the daemon is running
    /// one.
    #[serde(default)]
    pub next_poll: Option<u64>,
    /// Set while a deploy run of this watch is in flight.
    #[serde(default)]
    pub running: Option<RunningInfo>,
    pub hosts: Vec<HostStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningInfo {
    pub rev: String,
    pub started: u64,
    pub trigger: String,
}

/// Why a pending host could not be reached, as the agent's probe
/// classified ssh's stderr. `Down` is the sleeping host the pending
/// machinery was built for; the other two mean the host *answered*
/// on port 22 and the problem is on the ssh layer — something for a
/// human, not a wait — so no view may draw them as asleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfflineKind {
    /// Name resolution, connect, or route failure: nobody answered.
    #[default]
    Down,
    /// sshd answered and rejected the agent (auth or host key).
    Denied,
    /// TCP connected but the ssh handshake never completed: no banner
    /// within the timeout, or the connection was closed/reset during
    /// identification. A hung or overloaded sshd.
    Stalled,
}

impl OfflineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Denied => "denied",
            Self::Stalled => "stalled",
        }
    }

    /// The per-host run outcome that records this kind.
    pub fn outcome(self) -> Outcome {
        match self {
            Self::Down => Outcome::Offline,
            Self::Denied => Outcome::Denied,
            Self::Stalled => Outcome::Stalled,
        }
    }
}

/// What one deploy round did to one host. Serialised as the lowercase
/// variant name — the same strings the agent wrote when this was a
/// bare `String`, so old state files and older agents still parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Deployed.
    Ok,
    /// Already running the watched revision; recorded without deploying.
    Adopted,
    /// Target differs from the repo; the agent refused to overwrite it.
    Held,
    /// Pending: nobody answered ([`OfflineKind::Down`]).
    Offline,
    /// Pending: sshd answered and refused ([`OfflineKind::Denied`]).
    Denied,
    /// Pending: port open, no handshake ([`OfflineKind::Stalled`]).
    Stalled,
    /// The deploy ran and failed; the host is parked at this revision.
    Failed,
    /// The user cancelled the run; parked like a failure.
    Cancelled,
    /// A string this build doesn't know (a newer agent). Changes nothing.
    #[serde(other)]
    Unknown,
}

impl Outcome {
    /// Every outcome, in the order run summaries list them.
    pub const ALL: [Self; 9] = [
        Self::Ok,
        Self::Adopted,
        Self::Held,
        Self::Offline,
        Self::Denied,
        Self::Stalled,
        Self::Failed,
        Self::Cancelled,
        Self::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Adopted => "adopted",
            Self::Held => "held",
            Self::Offline => "offline",
            Self::Denied => "denied",
            Self::Stalled => "stalled",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// The pending kind, for the three outcomes that leave the update
    /// pending; `None` otherwise.
    pub fn pending_kind(self) -> Option<OfflineKind> {
        match self {
            Self::Offline => Some(OfflineKind::Down),
            Self::Denied => Some(OfflineKind::Denied),
            Self::Stalled => Some(OfflineKind::Stalled),
            _ => None,
        }
    }

    /// Ended with the host in good standing (deployed or adopted).
    pub fn is_success(self) -> bool {
        matches!(self, Self::Ok | Self::Adopted)
    }

    /// Needs a human's attention: a hold, a park, or a host that
    /// answered and won't let the agent in. A sleeping host resolves
    /// itself; an unknown outcome is a newer agent's business.
    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            Self::Held | Self::Denied | Self::Stalled | Self::Failed | Self::Cancelled
        )
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStatus {
    pub name: String,
    pub paused: bool,
    #[serde(default)]
    pub deployed_rev: Option<String>,
    #[serde(default)]
    pub deployed_time: Option<u64>,
    #[serde(default)]
    pub failed_rev: Option<String>,
    #[serde(default)]
    pub failed_time: Option<u64>,
    #[serde(default)]
    pub failed_message: Option<String>,
    /// What ssh last said when the agent could not get in. Cleared by
    /// a successful deploy, so it never contradicts `deployed_*`.
    #[serde(default)]
    pub unreachable: Option<String>,
    /// Set when the pre-deploy probe could not get in (catch-up
    /// pending): the revision waiting to land and when that was.
    #[serde(default)]
    pub offline_rev: Option<String>,
    #[serde(default)]
    pub offline_time: Option<u64>,
    /// With `offline_rev`: the host answered and refused the agent
    /// (auth or host key). Superseded by `offline_kind`; kept so a
    /// 0.18 agent's verdict still reads (see [`Self::pending_kind`]).
    #[serde(default)]
    pub offline_denied: bool,
    /// With `offline_rev`: what kind of miss the probe saw. Absent
    /// from agents before 0.19, which only knew down vs denied.
    #[serde(default)]
    pub offline_kind: Option<OfflineKind>,
    /// First-encounter hold: the host runs something other than the
    /// watched revision and the agent refused to deploy over it.
    #[serde(default)]
    pub held_rev: Option<String>,
    #[serde(default)]
    pub held_time: Option<u64>,
    /// The human ok'd taking the next update round (adoption pending).
    #[serde(default)]
    pub approved: bool,
}

impl HostStatus {
    /// The kind of the pending miss, if an update is pending. Reads
    /// `offline_kind` and falls back to the older `offline_denied`
    /// flag, so the TUI needs no version gate for this field.
    pub fn pending_kind(&self) -> Option<OfflineKind> {
        self.offline_rev.as_ref()?;
        Some(self.offline_kind.unwrap_or(if self.offline_denied {
            OfflineKind::Denied
        } else {
            OfflineKind::Down
        }))
    }
}

/// Per-host outcome inside a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRun {
    pub host: String,
    pub outcome: Outcome,
    #[serde(default)]
    pub message: Option<String>,
}

/// One run in `GET /history` — a run record minus its log, which is
/// fetched separately via `GET /log`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub watch: String,
    pub id: u64,
    pub rev: String,
    pub trigger: String,
    pub started: u64,
    #[serde(default)]
    pub finished: Option<u64>,
    pub hosts: Vec<HostRun>,
    /// Number of captured log lines (retrievable via `/log`).
    pub log_lines: usize,
}

/// Reply for the POST verbs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OkReply {
    pub ok: bool,
    pub message: String,
}

/// Error body for non-2xx replies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorReply {
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The enum replaced a bare string on disk and on the wire: every
    /// variant must serialise to exactly the string it used to be.
    #[test]
    fn outcome_serialises_as_the_old_strings() {
        for o in Outcome::ALL {
            if o == Outcome::Unknown {
                continue;
            }
            let json = serde_json::to_string(&o).unwrap();
            assert_eq!(json, format!("\"{}\"", o.as_str()));
            let back: Outcome = serde_json::from_str(&json).unwrap();
            assert_eq!(back, o);
        }
    }

    #[test]
    fn unknown_outcome_strings_parse_instead_of_failing() {
        // "skipped" was documented but never produced; a newer agent
        // may add outcomes. Neither may break an older client.
        let o: Outcome = serde_json::from_str("\"skipped\"").unwrap();
        assert_eq!(o, Outcome::Unknown);
    }

    #[test]
    fn pending_kinds_round_trip_through_outcome() {
        for k in [OfflineKind::Down, OfflineKind::Denied, OfflineKind::Stalled] {
            assert_eq!(k.outcome().pending_kind(), Some(k));
        }
        assert_eq!(Outcome::Failed.pending_kind(), None);
    }
}
