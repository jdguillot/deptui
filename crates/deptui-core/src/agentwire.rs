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
    /// With `failed_rev`: the park was the user's own cancel, not a
    /// failed deploy. Absent from agents before 0.19.3 (see
    /// [`Self::is_cancelled`] for the fallback).
    #[serde(default)]
    pub failed_cancelled: Option<bool>,
    /// A one-shot `boot-next` is standing: the host's next deploy
    /// installs a boot entry instead of switching. Absent before 0.19.4.
    #[serde(default)]
    pub boot_next: bool,
    /// The boot entry (system store path) a `--boot` deploy left and
    /// the host has not booted yet; deploys keep using `--boot` until
    /// it does. Absent before 0.19.4.
    #[serde(default)]
    pub reboot_pending: Option<String>,
}

impl HostStatus {
    /// The park at `failed_rev` was a user cancel. Agents before 0.19.3
    /// didn't say; their cancel message always contained "cancelled",
    /// so that is the fallback — here and nowhere else.
    pub fn is_cancelled(&self) -> bool {
        self.failed_rev.is_some()
            && self.failed_cancelled.unwrap_or_else(|| {
                self.failed_message
                    .as_deref()
                    .is_some_and(|m| m.contains("cancelled"))
            })
    }

    /// The host's one headline state. Every view (agent rows, the
    /// main list's badge, the title notice, the CLI) reads this
    /// instead of ranking the fields itself.
    pub fn verdict(&self) -> HostVerdict {
        // The standing approval outranks the parks it unlocks —
        // approving a cancelled host otherwise left `!` in place with
        // no sign the approval registered.
        if self.approved {
            return HostVerdict::Approved;
        }
        if self.failed_rev.is_some() {
            return if self.is_cancelled() {
                HostVerdict::Cancelled
            } else {
                HostVerdict::Failed
            };
        }
        match self.pending_kind() {
            // Up but locked out / port open but sshd hung: both for
            // the human, so they outrank a hold.
            Some(OfflineKind::Denied) => return HostVerdict::Denied,
            Some(OfflineKind::Stalled) => return HostVerdict::Stalled,
            _ => {}
        }
        if self.held_rev.is_some() {
            HostVerdict::Held
        } else if self.offline_rev.is_some() {
            HostVerdict::Offline
        } else if self.paused {
            HostVerdict::Paused
        } else if self.deployed_rev.is_some() {
            HostVerdict::Deployed
        } else {
            HostVerdict::Never
        }
    }

    /// The host's state as ordered, toned text segments — the one
    /// wording every view prints. `when` formats a unix time ("3m
    /// ago" in the TUI, a timestamp in the CLI); a view renders
    /// [`Segment::detail`] and [`Segment::action`] its own way.
    pub fn segments(&self, when: &dyn Fn(u64) -> String) -> Vec<Segment> {
        let mut out = Vec::new();
        if self.paused {
            out.push(Segment::new("paused".into(), Tone::Muted));
        }
        if let (Some(rev), Some(t)) = (&self.deployed_rev, self.deployed_time) {
            out.push(Segment::new(
                format!("deployed {} {}", short_rev(rev), when(t)),
                Tone::Success,
            ));
        }
        if let Some(rev) = &self.failed_rev {
            if self.is_cancelled() {
                // "FAILED" is the wrong volume for the user's own cancel.
                out.push(Segment::new(
                    format!("cancelled {}", short_rev(rev)),
                    Tone::Warning,
                ));
            } else {
                let mut seg =
                    Segment::new(format!("failed {}", short_rev(rev)), Tone::Error).strong();
                seg.detail = self
                    .failed_message
                    .as_deref()
                    .and_then(|m| m.lines().next())
                    .filter(|m| !m.is_empty())
                    .map(str::to_string);
                out.push(seg);
            }
        }
        // An approved hold is no longer a call to action: the segment
        // becomes the approval itself.
        if let Some(rev) = &self.held_rev {
            out.push(if self.approved {
                let mut s = Segment::new(
                    format!("approved {} — takes the next update round", short_rev(rev)),
                    Tone::Accent,
                )
                .strong();
                s.action = Some(Action::Revoke);
                s
            } else {
                let mut s = Segment::new(
                    format!("HELD {} — target differs from repo", short_rev(rev)),
                    Tone::Warning,
                )
                .strong();
                s.action = Some(Action::Approve);
                s
            });
        }
        if let (Some(rev), Some(t)) = (&self.offline_rev, self.offline_time) {
            // One segment per probe: state, what is waiting, then ssh's
            // reason. A separate "unreachable: …" made one miss read
            // as two problems.
            let why = self
                .unreachable
                .as_deref()
                .map(|u| format!(" — {u}"))
                .unwrap_or_default();
            let (what, tone, strong) = match self.pending_kind() {
                Some(OfflineKind::Denied) => ("ssh denied", Tone::Error, true),
                Some(OfflineKind::Stalled) => ("ssh unresponsive", Tone::Warning, true),
                _ => ("offline", Tone::Warning, false),
            };
            let mut seg = Segment::new(
                format!("{what} {} — {} pending{why}", when(t), short_rev(rev)),
                tone,
            );
            seg.strong = strong;
            out.push(seg);
        } else if let Some(u) = &self.unreachable {
            out.push(Segment::new(format!("unreachable: {u}"), Tone::Error));
        }
        // An approval with no hold to fold into (unadopted, or
        // unlocking a failed/cancelled park) gets its own segment.
        if self.approved && self.held_rev.is_none() {
            let mut s = Segment::new(
                "approved — takes the next update round".into(),
                Tone::Accent,
            )
            .strong();
            s.action = Some(Action::Revoke);
            out.push(s);
        }
        if let Some(entry) = &self.reboot_pending {
            out.push(Segment::new(
                format!(
                    "reboot pending into {} — deploys use --boot until then",
                    short_store_name(entry)
                ),
                Tone::Warning,
            ));
        }
        if self.boot_next {
            out.push(Segment::new(
                "boot-next — the next deploy installs a boot entry".into(),
                Tone::Accent,
            ));
        }
        if out.is_empty() {
            out.push(Segment::new("never deployed".into(), Tone::Muted));
        }
        out
    }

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

/// Short revision as every agent view prints it.
pub fn short_rev(rev: &str) -> &str {
    &rev[..rev.len().min(10)]
}

/// A store path as a human reads it: the name after the hash
/// (`nixos-system-web-26.11.20261215.30b3644`).
pub fn short_store_name(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    match base.split_once('-') {
        Some((hash, name)) if hash.len() == 32 => name,
        _ => base,
    }
}

/// An agent host's headline state, in precedence order: when several
/// apply, the earlier variant wins (and `Ord` follows it, so merging
/// one host's verdicts across watches is `min`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostVerdict {
    /// The human ok'd the next round; outranks the park it unlocks.
    Approved,
    /// Parked: the deploy failed at this revision.
    Failed,
    /// Parked: the user cancelled the run.
    Cancelled,
    /// Pending, and the host is up but refuses the agent's ssh.
    Denied,
    /// Pending, port answers but sshd never completes the handshake.
    Stalled,
    /// Target differs from the repo; waiting for approval.
    Held,
    /// Pending, host asleep — resolves itself.
    Offline,
    Paused,
    Deployed,
    /// Nothing recorded yet.
    Never,
}

impl HostVerdict {
    /// The one-character state mark. Glyph-first: colour only
    /// reinforces, so no two verdicts share a glyph and tone.
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Approved => "↑",
            Self::Failed | Self::Cancelled => "!",
            Self::Denied => "⊘",
            Self::Stalled => "⊗",
            Self::Held => "≠",
            Self::Offline => "~",
            Self::Paused => "‖",
            Self::Deployed => "✓",
            Self::Never => "·",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Self::Approved => Tone::Accent,
            Self::Failed | Self::Denied => Tone::Error,
            Self::Cancelled | Self::Stalled | Self::Held | Self::Offline => Tone::Warning,
            Self::Paused | Self::Never => Tone::Muted,
            Self::Deployed => Tone::Success,
        }
    }

    /// Context rather than a call to action: the TUI greys the row.
    pub fn is_quiet(self) -> bool {
        self == Self::Offline
    }
}

/// Semantic colour slot for agent state text; each view maps it to
/// its own palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Success,
    Error,
    Warning,
    Accent,
    Muted,
}

/// What the human can do about a segment's state. Views render the
/// key or command for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Approve,
    Revoke,
}

/// One piece of a host's state line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub tone: Tone,
    /// Bold in the TUI: a call to action.
    pub strong: bool,
    /// Supporting text a view may shorten (the failure message).
    pub detail: Option<String>,
    pub action: Option<Action>,
}

impl Segment {
    fn new(text: String, tone: Tone) -> Self {
        Self {
            text,
            tone,
            strong: false,
            detail: None,
            action: None,
        }
    }

    fn strong(mut self) -> Self {
        self.strong = true;
        self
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
    fn host() -> HostStatus {
        HostStatus {
            name: "web".into(),
            paused: false,
            deployed_rev: None,
            deployed_time: None,
            failed_rev: None,
            failed_time: None,
            failed_message: None,
            unreachable: None,
            offline_rev: None,
            offline_time: None,
            offline_denied: false,
            offline_kind: None,
            held_rev: None,
            held_time: None,
            approved: false,
            failed_cancelled: None,
            boot_next: false,
            reboot_pending: None,
        }
    }

    fn rev() -> Option<String> {
        Some("abcdef1234567890".into())
    }

    #[test]
    fn verdict_precedence_table() {
        let failed = |h: &mut HostStatus| {
            h.failed_rev = rev();
            h.failed_message = Some("boom".into());
            h.failed_cancelled = Some(false);
        };
        let held = |h: &mut HostStatus| h.held_rev = rev();
        let pending = |k: OfflineKind| {
            move |h: &mut HostStatus| {
                h.offline_rev = rev();
                h.offline_time = Some(1);
                h.offline_kind = Some(k);
            }
        };
        type Setup = Box<dyn Fn(&mut HostStatus)>;
        let cases: Vec<(&str, Vec<Setup>, HostVerdict)> = vec![
            ("empty", vec![], HostVerdict::Never),
            (
                "deployed",
                vec![Box::new(|h| h.deployed_rev = rev())],
                HostVerdict::Deployed,
            ),
            (
                "paused over deployed",
                vec![
                    Box::new(|h| h.deployed_rev = rev()),
                    Box::new(|h| h.paused = true),
                ],
                HostVerdict::Paused,
            ),
            (
                "offline over paused",
                vec![
                    Box::new(|h| h.paused = true),
                    Box::new(pending(OfflineKind::Down)),
                ],
                HostVerdict::Offline,
            ),
            (
                "held over offline",
                vec![Box::new(pending(OfflineKind::Down)), Box::new(held)],
                HostVerdict::Held,
            ),
            (
                "denied over held",
                vec![Box::new(held), Box::new(pending(OfflineKind::Denied))],
                HostVerdict::Denied,
            ),
            (
                "stalled over held",
                vec![Box::new(held), Box::new(pending(OfflineKind::Stalled))],
                HostVerdict::Stalled,
            ),
            (
                "failed over denied",
                vec![Box::new(pending(OfflineKind::Denied)), Box::new(failed)],
                HostVerdict::Failed,
            ),
            (
                "approved over failed",
                vec![Box::new(failed), Box::new(|h| h.approved = true)],
                HostVerdict::Approved,
            ),
            (
                "approved over held on a deployed host",
                vec![
                    Box::new(|h| h.deployed_rev = rev()),
                    Box::new(held),
                    Box::new(|h| h.approved = true),
                ],
                HostVerdict::Approved,
            ),
        ];
        for (name, setup, want) in cases {
            let mut h = host();
            for f in &setup {
                f(&mut h);
            }
            assert_eq!(h.verdict(), want, "{name}");
        }
    }

    #[test]
    fn cancel_is_typed_with_a_fallback_for_old_agents() {
        let mut h = host();
        h.failed_rev = rev();
        h.failed_message = Some("cancelled by user".into());
        // Old agent: no flag, message says so.
        assert_eq!(h.verdict(), HostVerdict::Cancelled);
        // New agent: the flag wins over the text.
        h.failed_cancelled = Some(false);
        assert_eq!(h.verdict(), HostVerdict::Failed);
        h.failed_message = Some("boom".into());
        h.failed_cancelled = Some(true);
        assert_eq!(h.verdict(), HostVerdict::Cancelled);
    }

    #[test]
    fn segments_name_the_boot_override_and_the_pending_reboot() {
        let mut h = host();
        h.deployed_rev = rev();
        h.deployed_time = Some(1);
        h.boot_next = true;
        h.reboot_pending =
            Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-web-26.11".into());
        let segs = h.segments(&|_| "now".into());
        assert!(segs.iter().any(|s| s.text
            == "reboot pending into nixos-system-web-26.11 — deploys use --boot until then"
            && s.tone == Tone::Warning));
        assert!(segs
            .iter()
            .any(|s| s.text.starts_with("boot-next") && s.tone == Tone::Accent));
        // Context, not a new headline: the verdict is unchanged.
        assert_eq!(h.verdict(), HostVerdict::Deployed);
        // Older agents omit both fields.
        let old: HostStatus = serde_json::from_str(r#"{"name":"web","paused":false}"#).unwrap();
        assert!(!old.boot_next && old.reboot_pending.is_none());
    }

    #[test]
    fn short_store_name_drops_the_hash_only() {
        assert_eq!(
            short_store_name("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-web-1"),
            "nixos-system-web-1"
        );
        assert_eq!(short_store_name("not-a-store-path"), "not-a-store-path");
    }

    #[test]
    fn segments_word_an_approved_hold_as_the_approval() {
        let mut h = host();
        h.deployed_rev = rev();
        h.deployed_time = Some(1);
        h.held_rev = Some("1234567890abcdef".into());
        let segs = h.segments(&|_| "now".into());
        let held = segs.iter().find(|s| s.text.starts_with("HELD")).unwrap();
        assert_eq!(held.action, Some(Action::Approve));
        h.approved = true;
        let segs = h.segments(&|_| "now".into());
        assert!(segs.iter().all(|s| !s.text.starts_with("HELD")));
        let ok = segs
            .iter()
            .find(|s| s.text.starts_with("approved 1234567890"))
            .unwrap();
        assert_eq!((ok.tone, ok.action), (Tone::Accent, Some(Action::Revoke)));
        assert_eq!(
            segs.iter().filter(|s| s.text.contains("approved")).count(),
            1
        );
    }

    #[test]
    fn segments_keep_the_failure_reason_as_detail() {
        let mut h = host();
        h.failed_rev = rev();
        h.failed_message = Some("boom\nmore".into());
        let segs = h.segments(&|_| String::new());
        assert_eq!(segs[0].text, "failed abcdef1234");
        assert_eq!(segs[0].detail.as_deref(), Some("boom"));
    }

    #[test]
    fn never_deployed_is_the_fallback_segment() {
        let segs = host().segments(&|_| String::new());
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "never deployed");
    }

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
