//! The agent view: its state ([`AgentUi`]), the background results it
//! folds in ([`AgentUpdate`]), and its key handling. A child of `app`
//! so it shares `App`'s private machinery — the swapped-in log buffers
//! and [`App::handle_log_key`] — without widening `App`'s interface.
//!
//! The view replaces the main layout while open; the shared log fields
//! hold the agent log for that time (see `swap_log_state`).

use super::*;

/// Everything the agent view needs, plus the ambient state (badges,
/// failure notice) the main screen shows even when the view is closed.
pub struct AgentUi {
    /// Full-screen agent view open? Not an [`InputMode`]: password
    /// prompts and quit confirmation must still overlay it.
    pub open: bool,
    /// `(name, ssh)` pairs from settings; default agent first.
    pub agents: Vec<(String, String)>,
    /// Index into `agents` of the one currently shown.
    pub current: usize,
    pub status: Option<agentwire::AgentStatus>,
    pub error: Option<String>,
    pub loading: bool,
    /// Selected row in the flattened watch/host listing.
    pub sel: usize,
    /// The agent log's own state bundle. While the view is OPEN this
    /// holds the stashed MAIN job log; while closed it holds the agent
    /// log. `App::swap_log_state` flips them, which is what gives the
    /// agent log full parity — search, visual selection, yank, filter
    /// and rendering all run through the very same `App` fields and
    /// code paths as the main job log.
    pub log_state: LogStash,
    /// Host marks for the agent log's filter (Space in the watches
    /// pane), the analogue of the main screen's marked hosts.
    pub marked: Vec<String>,
    /// Which half of the agent view owns j/k: false = watches pane,
    /// true = the log. Tab toggles, like the main screen's focus.
    pub log_focused: bool,
    /// History backfill has been requested for the current agent.
    pub backfilled: bool,
    pub(super) tail_task: Option<JoinHandle<()>>,
    /// When the tail was last (re)started — throttles the automatic
    /// reconnect so a down agent isn't hammered with ssh attempts.
    pub(super) last_tail_start: Option<std::time::Instant>,
    /// Last op ack, shown in the view's footer.
    pub last_op: Option<String>,
    /// Two-step approval confirm: the (watch, host) awaiting the
    /// second `y`. The warning lives in the footer while this is set.
    pub pending_approve: Option<(String, String)>,
    /// Settings-file load error, surfaced in the view's empty state.
    pub settings_error: Option<String>,
    /// When the last status fetch was started — drives the view's
    /// 5s auto-refresh so a finished run can't leave a stale
    /// "running" chip on screen.
    pub(super) last_status_fetch: Option<std::time::Instant>,
    /// A deploy-node scan for agents is in flight.
    pub scanning: bool,
    /// At least one scan has completed (distinguishes "none found"
    /// from "haven't looked yet" in the empty state).
    pub scanned: bool,
    /// Per-node probe errors from the last scan, first line each.
    pub scan_failures: Vec<(String, String)>,
}

impl AgentUi {
    pub(super) fn new(settings: &Settings) -> Self {
        Self {
            open: false,
            agents: settings.agent_list(),
            current: 0,
            status: None,
            error: None,
            loading: false,
            sel: 0,
            log_state: LogStash::default(),
            marked: Vec::new(),
            log_focused: false,
            backfilled: false,
            tail_task: None,
            last_tail_start: None,
            last_op: None,
            pending_approve: None,
            settings_error: settings.load_error.clone(),
            last_status_fetch: None,
            scanning: false,
            scanned: false,
            scan_failures: Vec::new(),
        }
    }

    pub fn current_agent(&self) -> Option<(&str, &str)> {
        self.agents
            .get(self.current)
            .map(|(n, s)| (n.as_str(), s.as_str()))
    }

    /// Flattened `(watch index, host index)` rows of the status listing,
    /// the order the view renders and `sel` indexes.
    pub fn host_rows(&self) -> Vec<(usize, usize)> {
        let Some(status) = &self.status else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for (wi, w) in status.watches.iter().enumerate() {
            for hi in 0..w.hosts.len() {
                rows.push((wi, hi));
            }
        }
        rows
    }
}

/// Background results for the agent view, delivered over the shared
/// status channel as [`StatusUpdate::Agent`].
#[derive(Debug)]
pub(super) enum AgentUpdate {
    /// Agent status fetched over ssh (agent name, result).
    Status(String, Result<agentwire::AgentStatus, String>),
    /// Ack (or error) from a mutating agent verb.
    Op(Result<String, String>),
    /// One live log line from `deptui-agent tail`.
    Tail(String),
    /// Historic run logs fetched for the agent log's backfill,
    /// oldest line first.
    Backfill(Vec<String>),
    /// Deploy-node scan finished: `(node name, ssh target)` for every
    /// node that answered `deptui-agent status`, plus `(node, error)`
    /// for every one that didn't — shown in the empty state so a scan
    /// that finds nothing explains itself instead of shrugging.
    Discovered {
        found: Vec<(String, String)>,
        failed: Vec<(String, String)>,
    },
}

impl From<AgentUpdate> for StatusUpdate {
    fn from(u: AgentUpdate) -> Self {
        StatusUpdate::Agent(u)
    }
}

impl App {
    /// Fold one agent-view background result into state.
    pub(super) fn apply_agent_update(&mut self, update: AgentUpdate) {
        match update {
            AgentUpdate::Status(name, result) => {
                // Ignore replies from an agent the view has cycled away
                // from — only the current one may write the state.
                if self.agent.current_agent().map(|(n, _)| n == name) != Some(true) {
                    return;
                }
                self.agent.loading = false;
                match result {
                    Ok(status) => {
                        // Ambient managed-host map for badges + notice:
                        // one verdict per host, the most urgent across
                        // watches (`HostVerdict` orders by precedence).
                        self.agent_managed.clear();
                        for w in &status.watches {
                            for h in &w.hosts {
                                let v = h.verdict();
                                self.agent_managed
                                    .entry(h.name.clone())
                                    .and_modify(|cur| *cur = (*cur).min(v))
                                    .or_insert(v);
                            }
                        }
                        self.agent.status = Some(status);
                        self.agent.error = None;
                        let rows = self.agent.host_rows().len();
                        if rows > 0 && self.agent.sel >= rows {
                            self.agent.sel = rows - 1;
                        }
                    }
                    Err(e) => {
                        self.agent.error = Some(e);
                    }
                }
            }
            AgentUpdate::Op(result) => match result {
                Ok(msg) => {
                    self.push_log(&format!("[agent] {msg}"), false);
                    self.agent.last_op = Some(msg);
                    // The op changed daemon state; re-fetch so the view
                    // and badges catch up.
                    self.fetch_agent_status();
                }
                Err(e) => {
                    self.push_log(&format!("[agent] ! {e}"), true);
                    self.agent.last_op = Some(format!("! {e}"));
                }
            },
            AgentUpdate::Discovered { found, failed } => {
                self.agent.scanning = false;
                self.agent.scanned = true;
                self.agent.scan_failures = failed;
                let mut added = false;
                for (name, target) in found {
                    // Configured entries win; discovery only fills gaps
                    // (matching either the agent name or its target).
                    let dup = self
                        .agent
                        .agents
                        .iter()
                        .any(|(n, s)| *n == name || *s == target);
                    if !dup {
                        self.agent.agents.push((name, target));
                        added = true;
                    }
                }
                if added && self.agent.open && self.agent.status.is_none() {
                    self.push_log(
                        &format!(
                            "[agent] discovered {} agent(s) on deploy nodes",
                            self.agent.agents.len()
                        ),
                        false,
                    );
                    self.fetch_agent_status();
                    self.start_agent_tail();
                }
            }
            AgentUpdate::Tail(line) => {
                self.push_agent_log_line(line);
            }
            AgentUpdate::Backfill(lines) => {
                // Prepend history before whatever streamed in live
                // while the fetch ran, keeping chronology, then cap.
                let parsed: Vec<LogEntry> =
                    lines.iter().map(|l| self.parse_agent_line(l)).collect();
                let buf = self.agent_log_mut();
                let live = std::mem::take(buf);
                buf.extend(parsed);
                buf.extend(live);
                joblog::cap(buf);
            }
        }
    }

    /// Does the agent auto-deploy any of these nodes? Drives the
    /// confirm-popup warning and its `p` shortcut.
    pub fn agent_manages_any(&self, hosts: &[String]) -> bool {
        hosts.iter().any(|h| self.agent_managed.contains_key(h))
    }

    /// Flip which log (main or agent) occupies the shared `App` log
    /// fields. Called on view open and close; everything between sees
    /// a normal job log and cannot tell which one it is.
    pub(super) fn swap_log_state(&mut self) {
        std::mem::swap(&mut self.log, &mut self.agent.log_state.entries);
        std::mem::swap(&mut self.job_log_scroll, &mut self.agent.log_state.scroll);
        std::mem::swap(
            &mut self.job_log_top_offset,
            &mut self.agent.log_state.top_offset,
        );
        std::mem::swap(&mut self.visual_sel, &mut self.agent.log_state.visual);
        std::mem::swap(&mut self.log_search, &mut self.agent.log_state.search);
        std::mem::swap(
            &mut self.log_search_match_idx,
            &mut self.agent.log_state.search_match_idx,
        );
    }

    /// The MAIN job log buffer, wherever it currently lives.
    pub(super) fn main_log_mut(&mut self) -> &mut Vec<LogEntry> {
        if self.agent.open {
            &mut self.agent.log_state.entries
        } else {
            &mut self.log
        }
    }

    /// The AGENT log buffer, wherever it currently lives.
    pub(super) fn agent_log_mut(&mut self) -> &mut Vec<LogEntry> {
        if self.agent.open {
            &mut self.log
        } else {
            &mut self.agent.log_state.entries
        }
    }

    /// Ingest one agent log line ("[tag] text"): the tag becomes the
    /// entry's host when it names a configured host, so the host
    /// filter works; watch-level lines stay untagged and are always
    /// visible, like the main screen's app-level messages.
    pub(super) fn push_agent_log_line(&mut self, line: String) {
        let entry = self.parse_agent_line(&line);
        let buf = self.agent_log_mut();
        buf.push(entry);
        joblog::cap(buf);
    }

    pub(super) fn parse_agent_line(&self, line: &str) -> LogEntry {
        let mut host = None;
        let mut text = line.to_string();
        if let Some(rest) = line.strip_prefix('[') {
            if let Some((tag, body)) = rest.split_once("] ") {
                let is_host = self
                    .agent
                    .status
                    .as_ref()
                    .map(|st| {
                        st.watches
                            .iter()
                            .any(|w| w.hosts.iter().any(|h| h.name == tag))
                    })
                    // No status yet: assume host — worst case a watch
                    // tag is filterable until status arrives.
                    .unwrap_or(true);
                if is_host {
                    host = Some(tag.to_string());
                    text = body.to_string();
                }
            }
        }
        let is_err = text.contains("FAILED") || text.starts_with('!');
        LogEntry {
            text,
            is_err,
            host,
            kind: LogKind::Plain,
        }
    }

    /// The host name the agent log filters to when nothing is marked:
    /// the watches pane's selected row.
    pub fn selected_agent_host_name(&self) -> Option<String> {
        let rows = self.agent.host_rows();
        let (wi, hi) = *rows.get(self.agent.sel)?;
        let st = self.agent.status.as_ref()?;
        Some(st.watches.get(wi)?.hosts.get(hi)?.name.clone())
    }

    /// Backfill the agent log from stored run history (newest runs
    /// first, oldest lines first once assembled), capped like the live
    /// buffer. One fetch per view/agent; `r` on an empty log retries.
    pub(super) fn backfill_agent_log(&mut self) {
        if self.agent.backfilled {
            return;
        }
        self.agent.backfilled = true;
        let Some((_, ssh)) = self.agent.current_agent() else {
            return;
        };
        let ssh = ssh.to_string();
        let tx = self.status_tx.clone();
        let env = self.askpass_env.clone();
        tokio::spawn(async move {
            let mut lines: Vec<String> = Vec::new();
            if let Ok(runs) = agentclient::fetch_history(&ssh, &env).await {
                // fetch_history returns newest-first; collect whole runs
                // until the cap, then restore chronological order.
                let mut chunks: Vec<Vec<String>> = Vec::new();
                let mut total = 0usize;
                for run in &runs {
                    if total >= joblog::MAX_LINES {
                        break;
                    }
                    if let Ok(log) =
                        agentclient::fetch_run_log(&ssh, &env, &run.watch, run.id).await
                    {
                        total += log.len();
                        chunks.push(log);
                    }
                }
                for chunk in chunks.into_iter().rev() {
                    lines.extend(chunk);
                }
            }
            let _ = tx.send(AgentUpdate::Backfill(lines).into()).await;
        });
    }

    /// `a` — open the full-screen agent view. Always opens: with no
    /// agents configured the view renders setup instructions (and any
    /// settings parse error) instead of being a dead key.
    pub(super) fn open_agent_view(&mut self) {
        self.agent.open = true;
        self.agent.sel = 0;
        self.agent.log_focused = false;
        // From here the shared log fields ARE the agent log.
        self.swap_log_state();
        if !self.agent.agents.is_empty() {
            self.fetch_agent_status();
            self.start_agent_tail();
            self.backfill_agent_log();
        } else {
            // Zero-config path: the flake already names every host —
            // ask them who runs an agent instead of demanding a
            // client-side settings file.
            self.scan_for_agents();
        }
    }

    /// Probe every deploy node for a running agent, in parallel.
    /// BatchMode + short timeouts: a host that is down or would
    /// prompt for a password is simply not discoverable this way —
    /// the settings file remains the override for those (and for
    /// agent hosts that aren't deploy nodes at all).
    pub(super) fn scan_for_agents(&mut self) {
        if self.agent.scanning {
            return;
        }
        self.agent.scanning = true;
        let candidates: Vec<(String, String)> = self
            .nodes
            .iter()
            .map(|n| {
                let override_ = self.override_for(&n.name);
                (
                    n.name.clone(),
                    crate::host::build_ssh_target(n, "system", override_),
                )
            })
            .collect();
        let tx = self.status_tx.clone();
        tokio::spawn(async move {
            let mut found = Vec::new();
            // Is one of the nodes this very machine? Resolved in
            // parallel: a node that needs a DNS round-trip (or times
            // one out) must not hold up the scan.
            let local_node = futures::future::join_all(
                candidates
                    .iter()
                    .map(|(_, target)| agentclient::is_local(target)),
            )
            .await
            .into_iter()
            .any(|local| local);
            // If not, the machine running the TUI may still be an agent
            // host — one that simply isn't a deploy node, which the
            // scan would otherwise never look at. Probing it costs one
            // local exec, and it is reported only on success: a
            // workstation without an agent is the normal case, not a
            // scan failure worth listing next to the nodes'.
            if !local_node {
                if let Some(me) = crate::localhost::local_hostname() {
                    let target = agentclient::LOCAL_TARGET.to_string();
                    if agentclient::probe(&target).await.is_ok() {
                        found.push((me.to_string(), target));
                    }
                }
            }
            let probes = candidates.into_iter().map(|(name, target)| async move {
                match agentclient::probe(&target).await {
                    Ok(_) => Ok((name, target)),
                    Err(e) => {
                        // The remote CLI prints anyhow chains multi-line
                        // ("Error: <context>\n\nCaused by:\n  <cause>") and
                        // the cause is the informative part — keeping only
                        // the first line once hid "Permission denied"
                        // behind socket-path boilerplate. Collapse the
                        // chain into one line instead.
                        let msg = format!("{e:#}");
                        let joined = msg
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty() && *l != "Caused by:")
                            .collect::<Vec<_>>()
                            .join(" — ");
                        Err((name, joined))
                    }
                }
            });
            let mut failed = Vec::new();
            for r in futures::future::join_all(probes).await {
                match r {
                    Ok(hit) => found.push(hit),
                    Err(miss) => failed.push(miss),
                }
            }
            let _ = tx
                .send(AgentUpdate::Discovered { found, failed }.into())
                .await;
        });
    }

    pub(super) fn close_agent_view(&mut self) {
        // Order matters: swap back while `open` is still true would
        // invert the buffer helpers. Flip the flag, then restore.
        self.agent.open = false;
        self.swap_log_state();
        self.stop_agent_tail();
    }

    /// Kick off a background status fetch of the current agent.
    pub(super) fn fetch_agent_status(&mut self) {
        let Some((name, ssh)) = self.agent.current_agent() else {
            return;
        };
        let (name, ssh) = (name.to_string(), ssh.to_string());
        self.agent.loading = true;
        self.agent.last_status_fetch = Some(std::time::Instant::now());
        let tx = self.status_tx.clone();
        let env = self.askpass_env.clone();
        tokio::spawn(async move {
            let result = agentclient::fetch_status(&ssh, &env)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(AgentUpdate::Status(name, result).into()).await;
        });
    }

    /// Run a mutating agent verb in the background; the ack (or error)
    /// comes back as [`AgentUpdate::Op`].
    pub(super) fn agent_op(&mut self, verb: agentclient::Verb) {
        let Some((_, ssh)) = self.agent.current_agent() else {
            return;
        };
        let ssh = ssh.to_string();
        let tx = self.status_tx.clone();
        let env = self.askpass_env.clone();
        tokio::spawn(async move {
            let result = agentclient::op(&ssh, &env, &verb)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(AgentUpdate::Op(result).into()).await;
        });
    }

    /// Restart the tail when its ssh stream has ended. The agent
    /// restarts itself on updates (by design), which kills the SSE
    /// stream and with it the one-shot tail — without this, the view
    /// showed backfilled history and a running spinner while the
    /// current run's lines silently went nowhere. Throttled to the
    /// status heartbeat's cadence (20s while the agent is
    /// unreachable), which is what calls it.
    pub(super) fn ensure_agent_tail(&mut self) {
        let dead = match &self.agent.tail_task {
            Some(task) => task.is_finished(),
            None => false, // never started (no agents): nothing to revive
        };
        if !dead {
            return;
        }
        let interval = if self.agent.error.is_some() { 20 } else { 5 };
        if self
            .agent
            .last_tail_start
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(interval))
        {
            return;
        }
        self.start_agent_tail();
    }

    pub(super) fn start_agent_tail(&mut self) {
        self.stop_agent_tail();
        let Some((_, ssh)) = self.agent.current_agent() else {
            return;
        };
        let ssh = ssh.to_string();
        self.agent.last_tail_start = Some(std::time::Instant::now());
        let tx = self.status_tx.clone();
        let handle = agentclient::spawn_tail(ssh, self.askpass_env.clone(), move |line| {
            // Best-effort: a full channel drops tail lines rather than
            // blocking the reader (the history endpoint has the truth).
            let _ = tx.try_send(AgentUpdate::Tail(line).into());
        });
        self.agent.tail_task = Some(handle);
    }

    pub(super) fn stop_agent_tail(&mut self) {
        if let Some(task) = self.agent.tail_task.take() {
            // kill_on_drop on the ssh child reaps it with the task.
            task.abort();
        }
    }

    /// Key handling while the agent view is open (Normal input mode).
    pub(super) fn handle_key_agent(&mut self, key: KeyEvent) {
        let rows = self.agent.host_rows();
        // A pending approval confirm unwinds first: Esc cancels it
        // (rather than closing the view), Enter confirms below, any
        // other key falls through.
        if self.agent.pending_approve.is_some() && key.code == KeyCode::Esc {
            self.agent.pending_approve = None;
            return;
        }

        // ---- log keys: the main screen's handler, not a copy ----
        // The buffers are swapped while the view is open, so the same
        // code drives both logs.
        if self.handle_log_key(key, self.agent.log_focused, |app| {
            app.agent.log_focused = true
        }) {
            return;
        }
        if key.code == KeyCode::Tab {
            self.agent.log_focused = !self.agent.log_focused;
            return;
        }

        match key.code {
            // Esc reaches here only with no selection or search left
            // to unwind (handle_log_key): then it means "close".
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('a') => self.close_agent_view(),
            // The log pane's j/k scroll was consumed above.
            KeyCode::Char('j') | KeyCode::Down => {
                if !rows.is_empty() {
                    self.agent.sel = (self.agent.sel + 1) % rows.len();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if !rows.is_empty() {
                    self.agent.sel = (self.agent.sel + rows.len() - 1) % rows.len();
                }
            }
            // Space — mark/unmark the selected host for the log filter,
            // mirroring the main screen's marks.
            KeyCode::Char(' ') => {
                if let Some(name) = self.selected_agent_host_name() {
                    if let Some(i) = self.agent.marked.iter().position(|m| m == &name) {
                        self.agent.marked.remove(i);
                    } else {
                        self.agent.marked.push(name);
                    }
                }
            }
            KeyCode::Char('r') => {
                if self.agent.agents.is_empty() {
                    self.scan_for_agents();
                } else {
                    self.fetch_agent_status();
                }
            }
            // `u` — ask the agent to poll now (all watches).
            KeyCode::Char('u') => self.agent_op(agentclient::Verb::Kick),
            // `p` — pause/resume the selected host.
            KeyCode::Char('p') => {
                if let Some((watch, host, paused)) = self.selected_agent_host(&rows) {
                    self.agent_op(if paused {
                        agentclient::Verb::Resume { watch, host }
                    } else {
                        agentclient::Verb::Pause { watch, host }
                    });
                }
            }
            // `P` — pause/resume the whole agent.
            KeyCode::Char('P') => {
                let paused = self
                    .agent
                    .status
                    .as_ref()
                    .map(|s| s.paused)
                    .unwrap_or(false);
                self.agent_op(if paused {
                    agentclient::Verb::ResumeAll
                } else {
                    agentclient::Verb::PauseAll
                });
            }
            // `x` — stop the run in flight (mirrors the main screen's
            // cancel key). Pause only gates future polls; this is the
            // stop button.
            KeyCode::Char('x') => self.agent_op(agentclient::Verb::Cancel),
            // Enter — approve the selected host for the next update
            // round (two-step: first press shows the warning footer,
            // second confirms; on an approved host, revokes). The
            // agent never deploys immediately on this.
            KeyCode::Enter => {
                let Some((watch, host, _)) = self.selected_agent_host(&rows) else {
                    return;
                };
                let approved = self
                    .agent
                    .status
                    .as_ref()
                    .and_then(|s| {
                        let (wi, hi) = *rows.get(self.agent.sel)?;
                        Some(s.watches.get(wi)?.hosts.get(hi)?.approved)
                    })
                    .unwrap_or(false);
                if approved {
                    self.agent_op(agentclient::Verb::Revoke { watch, host });
                    self.agent.pending_approve = None;
                } else if self.agent.pending_approve.as_ref()
                    == Some(&(watch.clone(), host.clone()))
                {
                    self.agent.pending_approve = None;
                    self.agent_op(agentclient::Verb::Approve { watch, host });
                } else {
                    self.agent.pending_approve = Some((watch, host));
                }
            }
            // `[` / `]` — cycle between configured agents. The log
            // belongs to the agent, so it resets and backfills anew.
            KeyCode::Char('[') | KeyCode::Char(']') => {
                let n = self.agent.agents.len();
                if n > 1 {
                    self.agent.current = if key.code == KeyCode::Char(']') {
                        (self.agent.current + 1) % n
                    } else {
                        (self.agent.current + n - 1) % n
                    };
                    self.agent.status = None;
                    self.agent.error = None;
                    // The badges described the agent we just left.
                    self.agent_managed.clear();
                    self.agent.sel = 0;
                    self.agent_log_mut().clear();
                    self.agent.backfilled = false;
                    self.agent.marked.clear();
                    self.backfill_agent_log();
                    self.fetch_agent_status();
                    self.start_agent_tail();
                }
            }
            _ => {}
        }
    }

    /// `(watch name, host name, paused)` of the selected view row.
    pub(super) fn selected_agent_host(
        &self,
        rows: &[(usize, usize)],
    ) -> Option<(String, String, bool)> {
        let (wi, hi) = *rows.get(self.agent.sel)?;
        let status = self.agent.status.as_ref()?;
        let w = status.watches.get(wi)?;
        let h = w.hosts.get(hi)?;
        Some((w.name.clone(), h.name.clone(), h.paused))
    }
}
