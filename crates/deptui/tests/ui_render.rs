//! Rendering smoke tests.
//!
//! `ui::draw` walks every pane, every popup, and the windowed job log on
//! each frame, and none of it is exercised by the unit tests — a panic or
//! a layout regression in there only shows up in front of the user. These
//! render the real widget tree into ratatui's `TestBackend` and assert on
//! the resulting cell buffer, which is also what guards the ratatui
//! upgrade: the API compiled unchanged, but "compiles" is not "renders".

use std::collections::BTreeMap;

use deptui::app::{App, FocusPane, InputMode, LogEntry, VisualMode, VisualSel};
use deptui::deploy::{Mode, ProfileSel};
use deptui::flake::{Node, Profile};
use deptui::ui;
use ratatui::backend::TestBackend;
use ratatui::Terminal;

/// Append a host-tagged log entry. Written against the public state
/// rather than a test-only setter so the tests exercise the same fields
/// the renderer reads.
fn log_line(app: &mut App, text: &str, host: &str) {
    app.log.push(LogEntry {
        text: text.to_string(),
        is_err: false,
        host: Some(host.to_string()),
        kind: deptui::host::LogKind::Plain,
    });
}

fn nodes() -> Vec<Node> {
    let mut profiles = BTreeMap::new();
    profiles.insert(
        "system".to_string(),
        Profile {
            user: None,
            ssh_user: None,
        },
    );
    profiles.insert(
        "home".to_string(),
        Profile {
            user: Some("jd".into()),
            ssh_user: None,
        },
    );
    vec![
        Node {
            name: "alpha".into(),
            hostname: "alpha.lan".into(),
            ssh_user: Some("root".into()),
            profiles: profiles.clone(),
            profiles_order: None,
        },
        Node {
            name: "beta".into(),
            hostname: "beta.lan".into(),
            ssh_user: None,
            profiles,
            profiles_order: None,
        },
    ]
}

/// Render one frame at `w`x`h` and return the buffer's text content.
fn render(app: &mut App, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
    terminal.draw(|f| ui::draw(f, app)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn renders_the_default_screen() {
    let mut app = App::new(".".into(), nodes());
    let out = render(&mut app, 120, 40);
    assert!(out.contains("deptui"), "{out}");
    assert!(out.contains("alpha"), "host list missing: {out}");
    assert!(out.contains("beta"), "host list missing: {out}");
    assert!(out.contains("job log"), "job log pane missing: {out}");
}

/// The adaptive-height logic in `draw` measures content against column
/// widths; the narrow end of the *supported* range is where it decides
/// to grow the strips. Anything below `MIN_WIDTH` x `MIN_HEIGHT` never
/// reaches that code — it gets the resize message instead, which
/// `too_small_terminals_get_a_resize_message_instead_of_a_broken_layout`
/// covers.
#[test]
fn renders_at_awkward_terminal_sizes() {
    for (w, h) in [(80, 24), (86, 30), (200, 60), (240, 80)] {
        let mut app = App::new(".".into(), nodes());
        for i in 0..50 {
            log_line(&mut app, &format!("line {i}"), "alpha");
        }
        let out = render(&mut app, w, h);
        assert!(!out.is_empty(), "empty render at {w}x{h}",);
    }
}

/// A terminal smaller than the layout's own minimums must not panic —
/// the user can drag a window to any size at any moment, including while
/// a popup is open. These sizes take the resize-message path, which is
/// itself rendered into an area of one cell in the worst case.
#[test]
fn survives_a_terminal_too_small_for_the_layout() {
    for (w, h) in [(1, 1), (2, 3), (10, 3), (20, 5), (5, 40)] {
        let mut app = App::new(".".into(), nodes());
        log_line(&mut app, "some output", "alpha");
        let _ = render(&mut app, w, h);

        // Popups do their own centred-rect maths, which is where a tiny
        // area is most likely to underflow.
        let mut app = App::new(".".into(), nodes());
        app.show_help = true;
        let _ = render(&mut app, w, h);

        let mut app = App::new(".".into(), nodes());
        app.input = InputMode::ConfirmQuit {
            deploy_running: true,
        };
        let _ = render(&mut app, w, h);
    }
}

/// Regression guard for the windowed job log: only the visible tail is
/// built, so an off-by-one in the window would drop the newest lines.
#[test]
fn job_log_shows_the_newest_lines_at_the_tail() {
    let mut app = App::new(".".into(), nodes());
    for i in 0..500 {
        log_line(&mut app, &format!("entry-{i:04}"), "alpha");
    }
    let out = render(&mut app, 120, 40);
    assert!(out.contains("entry-0499"), "tail line missing: {out}");
    assert!(
        !out.contains("entry-0000"),
        "the whole buffer should not be on screen",
    );
}

/// Scrolling back must reveal older lines, which is only true if the
/// window widens with the scroll offset.
#[test]
fn job_log_window_follows_the_scroll_offset() {
    let mut app = App::new(".".into(), nodes());
    for i in 0..500 {
        log_line(&mut app, &format!("entry-{i:04}"), "alpha");
    }
    render(&mut app, 120, 40); // establishes the viewport height
    app.job_log_scroll = 200;
    let out = render(&mut app, 120, 40);
    assert!(
        out.contains("entry-0299"),
        "scrolling back 200 entries should reveal entry-0299: {out}",
    );
    assert!(!out.contains("entry-0499"), "tail should be scrolled off");
}

#[test]
fn renders_every_popup_without_panicking() {
    let modes: Vec<(&str, InputMode)> = vec![
        ("overrides", InputMode::OverridesMenu),
        (
            "confirm deploy",
            InputMode::ConfirmDeploy {
                hosts: vec!["alpha".into(), "beta".into()],
                mode: Mode::Switch,
                profile: ProfileSel::All,
            },
        ),
        (
            "confirm quit",
            InputMode::ConfirmQuit {
                deploy_running: true,
            },
        ),
        (
            "identity picker",
            InputMode::EditIdentityPicker {
                entries: vec!["/home/me/.ssh/id_ed25519".into()],
                selected: 0,
                buf: String::new(),
            },
        ),
    ];
    for (label, mode) in modes {
        // Both a roomy terminal and the smallest one that still draws the
        // real layout: `centered_rect` divides the area down, so the
        // minimum size is where a popup's own maths is most likely to
        // collapse to zero rows.
        for (w, h) in [(120, 40), (80, 24)] {
            let mut app = App::new(".".into(), nodes());
            app.input = mode.clone();
            let out = render(&mut app, w, h);
            assert!(
                !out.trim().is_empty(),
                "{label} rendered nothing at {w}x{h}"
            );
        }
    }
}

/// The masked password widget must never put the plaintext on screen.
#[test]
fn password_popup_masks_the_buffer() {
    let mut app = App::new(".".into(), nodes());
    app.input = InputMode::PasswordPrompt {
        prompt: "[sudo] password for root:".into(),
        buf: deptui::app::SecretBuf::from("hunter2"),
        source: deptui::app::PromptSource::SudoPre,
    };
    let out = render(&mut app, 120, 40);
    assert!(
        !out.contains("hunter2"),
        "password rendered in clear: {out}"
    );
    assert!(out.contains("•••••••"), "mask missing: {out}");
}

#[test]
fn help_popup_renders_and_scrolls() {
    let mut app = App::new(".".into(), nodes());
    app.show_help = true;
    let first = render(&mut app, 120, 40);
    assert!(
        first.contains("visual selection"),
        "help body missing: {first}"
    );

    // The cheat sheet is taller than the popup, so the newer keys only
    // appear once it is scrolled. Walk down until they show up — this
    // also exercises the in-place scroll clamping.
    let mut found_c = false;
    let mut found_p = false;
    for _ in 0..40 {
        app.help_scroll = app.help_scroll.saturating_add(4);
        let out = render(&mut app, 120, 40);
        found_c |= out.contains("Shift+C");
        found_p |= out.contains("Shift+P");
        if found_c && found_p {
            break;
        }
    }
    assert!(found_c, "Shift+C never appeared while scrolling the help");
    assert!(found_p, "Shift+P never appeared while scrolling the help");
}

/// The help scroll is clamped in place by the renderer; pushing far past
/// the end must settle rather than scroll into blank space.
#[test]
fn help_popup_scroll_clamps_at_the_bottom() {
    let mut app = App::new(".".into(), nodes());
    app.show_help = true;
    app.help_scroll = u16::MAX;
    let out = render(&mut app, 120, 40);
    assert!(
        out.contains("toggles") || out.contains("badges") || out.contains("deploy"),
        "over-scrolled help rendered nothing useful: {out}",
    );
    assert!(app.help_scroll < u16::MAX, "help_scroll was never clamped");
}

#[test]
fn visual_selection_renders() {
    let mut app = App::new(".".into(), nodes());
    for i in 0..20 {
        log_line(&mut app, &format!("out-{i}"), "alpha");
    }
    app.focus = FocusPane::JobLog;
    app.visual_sel = Some(VisualSel {
        mode: VisualMode::Line,
        anchor: (19, 0),
        cursor: (19, 0),
    });
    let out = render(&mut app, 120, 40);
    assert!(out.contains("VISUAL"), "visual mode chip missing: {out}");
}

/// Below the layout's honest minimum the UI must say so rather than draw
/// five panes whose contents no longer fit inside them. The message has
/// to carry the numbers — "too small" alone leaves the user guessing how
/// much bigger.
#[test]
fn too_small_terminals_get_a_resize_message_instead_of_a_broken_layout() {
    for (w, h) in [(79, 40), (120, 23), (40, 12), (20, 6)] {
        let mut app = App::new(".".into(), nodes());
        log_line(&mut app, "some output", "alpha");
        let out = render(&mut app, w, h);
        assert!(
            out.contains("terminal too small"),
            "no resize message at {w}x{h}: {out}",
        );
        assert!(
            !out.contains("job log"),
            "real layout still drawn at {w}x{h}: {out}",
        );
        // Only the wider cases have room for the second line; the point
        // is that the ones that do actually report both sizes.
        if w >= 40 && h >= 3 {
            assert!(out.contains("80x24"), "required size missing: {out}");
        }
    }
}

/// The exact boundary renders the real thing — an off-by-one here would
/// hide the app from anyone running a stock 80x24 terminal.
#[test]
fn the_minimum_size_renders_the_real_layout() {
    let mut app = App::new(".".into(), nodes());
    let out = render(&mut app, 80, 24);
    assert!(!out.contains("terminal too small"), "gated at 80x24: {out}");
    assert!(out.contains("job log"), "job log pane missing: {out}");
}

/// Reachability is the one host-list column where colour used to be the
/// only signal. Each state needs its own glyph so the list survives
/// `NO_COLOR`, a monochrome terminal, and red/green colour blindness.
#[test]
fn each_reachability_state_has_its_own_glyph() {
    use deptui::host::{HostStatus, Reachability};

    // Assert against the host row itself: the toggles strip draws the
    // very same filled/hollow circles for its on/off dots, so a
    // whole-screen substring search would pass no matter what this
    // column rendered.
    fn host_row(out: &str, host: &str) -> String {
        out.lines()
            .find(|l| l.contains(host) && l.contains("sys:"))
            .unwrap_or_else(|| panic!("no host row for `{host}`: {out}"))
            .to_string()
    }

    for (reach, glyph, others) in [
        (Reachability::Online, "\u{25cf}", ["\u{25cb}", "\u{b7}"]),
        (Reachability::Offline, "\u{25cb}", ["\u{25cf}", "\u{b7}"]),
        (Reachability::Unknown, "\u{b7}", ["\u{25cf}", "\u{25cb}"]),
    ] {
        let mut app = App::new(".".into(), nodes());
        app.status.insert(
            "alpha".to_string(),
            HostStatus {
                reachability: reach,
                ..Default::default()
            },
        );

        let out = render(&mut app, 120, 40);
        let row = host_row(&out, "alpha");
        assert!(row.contains(glyph), "{reach:?} lost its glyph: {row}");
        for other in others {
            assert!(
                !row.contains(other),
                "{reach:?} rendered as `{other}`, which belongs to another state: {row}",
            );
        }
    }
}

// ---------------------------------------------------------------------------
// agent view
// ---------------------------------------------------------------------------

fn agent_status() -> deptui_core::agentwire::AgentStatus {
    use deptui_core::agentwire::*;
    AgentStatus {
        version: "0.1.0".into(),
        paused: false,
        pubkey: None,
        watches: vec![WatchStatus {
            name: "infra".into(),
            repo: "git@example.com:me/infra.git".into(),
            ref_label: "branch main".into(),
            paused: false,
            last_seen: Some("abcdef1234567890".into()),
            next_poll: None,
            running: None,
            hosts: vec![
                HostStatus {
                    name: "alpha".into(),
                    paused: false,
                    deployed_rev: Some("abcdef1234567890".into()),
                    deployed_time: Some(1),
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
                },
                HostStatus {
                    name: "beta".into(),
                    paused: false,
                    deployed_rev: None,
                    deployed_time: None,
                    failed_rev: Some("abcdef1234567890".into()),
                    failed_time: Some(2),
                    failed_message: Some("boom".into()),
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
                },
            ],
        }],
    }
}

fn app_with_agent() -> App {
    let settings: deptui::settings::Settings =
        toml::from_str("default_agent = \"homelab\"\n[agents.homelab]\nssh = \"me@box\"\n")
            .expect("settings");
    App::with_settings(".".into(), nodes(), settings)
}

/// The agent view replaces the main layout wholesale; a panic or an
/// overflow in its hand-built line assembly only shows up here.
#[test]
fn agent_view_renders_status_and_tail() {
    let mut app = app_with_agent();
    app.agent.open = true;
    app.agent.status = Some(agent_status());
    // The view is open, so the shared log fields hold the agent log.
    // Watch-level lines land untagged (always visible); host lines
    // carry the host and follow the filter.
    app.log.push(LogEntry {
        text: "run #1 (kick): deploying".into(),
        is_err: false,
        host: None,
        kind: deptui::host::LogKind::Plain,
    });
    log_line(&mut app, "building closure", "alpha");
    let out = render(&mut app, 120, 40);
    assert!(out.contains("agent"), "{out}");
    assert!(out.contains("homelab"), "agent name missing: {out}");
    assert!(out.contains("infra"), "watch missing: {out}");
    assert!(out.contains("branch main"), "ref label missing: {out}");
    // Lowercase with the reason attached — "FAILED" alone was the
    // wrong volume, especially for user-cancelled runs (which render
    // as "cancelled …" instead).
    assert!(
        out.contains("failed abcdef1234 — boom"),
        "failed host state missing: {out}"
    );
    assert!(out.contains("run #1"), "tail missing: {out}");
    // The main layout is replaced, not underdrawn.
    assert!(
        !out.contains("job log"),
        "main layout leaked through: {out}"
    );
}

/// A host the agent cannot log into is drawn as locked out, not as
/// asleep, and a sleeping host folds ssh's reason into its one
/// pending segment instead of listing "unreachable" as a second
/// problem. Both were live-use confusions: a grey row read as "down"
/// for a host that was up and refusing the key.
#[test]
fn agent_view_tells_locked_out_from_offline() {
    use deptui_core::agentwire::{HostStatus, OfflineKind};
    let mut app = app_with_agent();
    app.agent.open = true;
    let mut status = agent_status();
    status.watches[0].hosts = vec![
        HostStatus {
            name: "asleep".into(),
            paused: false,
            deployed_rev: None,
            deployed_time: None,
            failed_rev: None,
            failed_time: None,
            failed_message: None,
            unreachable: Some("ssh: Could not resolve hostname asleep".into()),
            offline_rev: Some("abcdef1234567890".into()),
            offline_time: Some(1),
            offline_denied: false,
            offline_kind: None,
            held_rev: None,
            held_time: None,
            approved: false,
            failed_cancelled: None,
            boot_next: false,
            reboot_pending: None,
        },
        HostStatus {
            name: "lockedout".into(),
            paused: false,
            deployed_rev: None,
            deployed_time: None,
            failed_rev: None,
            failed_time: None,
            failed_message: None,
            unreachable: Some("me@lockedout: Permission denied (publickey).".into()),
            offline_rev: Some("abcdef1234567890".into()),
            offline_time: Some(1),
            // A 0.18 agent's flag, no kind: the fallback must still
            // read it as denied.
            offline_denied: true,
            offline_kind: None,
            held_rev: None,
            held_time: None,
            approved: false,
            failed_cancelled: None,
            boot_next: false,
            reboot_pending: None,
        },
        HostStatus {
            name: "hung".into(),
            paused: false,
            deployed_rev: None,
            deployed_time: None,
            failed_rev: None,
            failed_time: None,
            failed_message: None,
            unreachable: Some("Connection timed out during banner exchange".into()),
            offline_rev: Some("abcdef1234567890".into()),
            offline_time: Some(1),
            offline_denied: false,
            offline_kind: Some(OfflineKind::Stalled),
            held_rev: None,
            held_time: None,
            approved: false,
            failed_cancelled: None,
            boot_next: false,
            reboot_pending: None,
        },
    ];
    app.agent.status = Some(status);
    let out = render(&mut app, 140, 40);
    assert!(
        out.contains("~ asleep  offline"),
        "sleeping host glyph/state missing: {out}"
    );
    // The reason follows the pending rev in the same segment (it may
    // wrap, so check the two halves).
    assert!(
        out.contains("abcdef1234 pending — ssh:")
            && out.contains("Could not resolve hostname asleep"),
        "reason not folded into the pending segment: {out}"
    );
    assert!(
        !out.contains("unreachable:"),
        "a pending host must not list its miss twice: {out}"
    );
    assert!(
        out.contains("⊘ lockedout  ssh denied"),
        "locked-out host must not read as offline: {out}"
    );
    assert!(
        out.contains("abcdef1234 pending —") && out.contains("me@lockedout: Permission denied"),
        "lockout reason missing: {out}"
    );
    // Port open, no handshake: its own glyph and label, not "offline".
    assert!(
        out.contains("⊗ hung  ssh unresponsive"),
        "hung host must not read as offline: {out}"
    );
    assert!(
        out.contains("banner exchange"),
        "stall reason missing: {out}"
    );
}

/// The footer hint strip must stack at hint boundaries on narrow
/// windows — a fixed 3-row footer clipped everything past the first
/// wrapped row, so the later hints (q:close included) went off screen.
#[test]
fn agent_footer_hints_stack_on_narrow_windows() {
    let mut app = app_with_agent();
    app.agent.open = true;
    app.agent.status = Some(agent_status());
    for (w, h) in [(120u16, 40u16), (80, 24)] {
        let out = render(&mut app, w, h);
        for hint in ["Tab:log/watches", "Enter:approve", "r:refresh", "q:close"] {
            assert!(
                out.contains(hint),
                "hint `{hint}` clipped at {w}x{h}: {out}"
            );
        }
    }
}

/// A fleet taller than the watches pane must scroll to the selection —
/// the pane used to render from the top and silently cut the rest off.
#[test]
fn agent_watches_scroll_to_the_selected_host() {
    let mut app = app_with_agent();
    app.agent.open = true;
    let mut status = agent_status();
    let template = status.watches[0].hosts[0].clone();
    status.watches[0].hosts = (0..40)
        .map(|i| {
            let mut h = template.clone();
            h.name = format!("host-{i:02}");
            h
        })
        .collect();
    app.agent.status = Some(status);
    app.agent.sel = 39;
    let out = render(&mut app, 120, 40);
    assert!(
        out.contains("host-39"),
        "selected bottom host not scrolled into view: {out}"
    );

    // Selection back at the top: no scroll, the header is visible.
    app.agent.sel = 0;
    let out = render(&mut app, 120, 40);
    assert!(out.contains("host-00"), "{out}");
    assert!(out.contains("infra"), "watch header lost at top: {out}");
}

/// The approval warning wraps on narrow windows; both keys of the
/// two-step confirm must stay visible.
#[test]
fn agent_approval_warning_survives_narrow_windows() {
    let mut app = app_with_agent();
    app.agent.open = true;
    app.agent.status = Some(agent_status());
    app.agent.pending_approve = Some(("infra".into(), "beta".into()));
    let out = render(&mut app, 80, 24);
    assert!(out.contains("confirms"), "Enter hint clipped: {out}");
    assert!(out.contains("cancels"), "Esc hint clipped: {out}");
}

/// The warning names what this approval does: beta is parked after a
/// failure, so there is no out-of-band generation to move off.
#[test]
fn agent_approval_warning_matches_the_host_state() {
    let mut app = app_with_agent();
    app.agent.open = true;
    app.agent.status = Some(agent_status());
    app.agent.pending_approve = Some(("infra".into(), "beta".into()));
    let out = render(&mut app, 160, 40);
    assert!(out.contains("retries beta"), "park wording missing: {out}");
    assert!(!out.contains("off its current generation"), "{out}");
}

/// An approved host must *look* approved even while a failed/cancelled
/// stamp is present — the `!` glyph outranking `↑` made approving a
/// cancelled host look like a dead key.
#[test]
fn agent_approved_cancelled_host_shows_the_approval() {
    let mut app = app_with_agent();
    app.agent.open = true;
    let mut status = agent_status();
    {
        let beta = &mut status.watches[0].hosts[1];
        beta.failed_message = Some("cancelled by user".into());
        beta.held_rev = Some("abcdef1234567890".into());
        beta.approved = true;
    }
    app.agent.status = Some(status);
    let out = render(&mut app, 120, 40);
    assert!(out.contains("↑ beta"), "approved glyph missing: {out}");
    // The row can wrap mid-phrase; the word itself must be visible.
    assert!(
        out.contains("approved"),
        "approved state text missing: {out}"
    );
}

/// Issue #3: approving a drift-guard hold — a host the agent *has*
/// deployed before — must change the sidebar row, not just the log.
/// The approval used to be gated on `deployed_rev.is_none()`, so the
/// row kept its `≠` glyph and "HELD … Enter approves" text.
#[test]
fn agent_approved_hold_on_deployed_host_shows_the_approval() {
    let mut app = app_with_agent();
    app.agent.open = true;
    let mut status = agent_status();
    {
        let alpha = &mut status.watches[0].hosts[0];
        assert!(alpha.deployed_rev.is_some());
        alpha.held_rev = Some("1234567890abcdef".into());
        alpha.held_time = Some(3);
    }
    app.agent.status = Some(status.clone());
    let out = render(&mut app, 160, 40);
    assert!(out.contains("≠ alpha"), "held glyph missing: {out}");
    assert!(out.contains("Enter approves"), "held hint missing: {out}");

    status.watches[0].hosts[0].approved = true;
    app.agent.status = Some(status);
    let out = render(&mut app, 160, 40);
    assert!(out.contains("↑ alpha"), "approved glyph missing: {out}");
    assert!(
        out.contains("approved 1234567890"),
        "approved wording missing: {out}"
    );
    assert!(
        !out.contains("Enter approves"),
        "approved host still asks to be approved: {out}"
    );
    assert!(out.contains("Enter revokes"), "revoke hint missing: {out}");
}

#[test]
fn agent_view_survives_empty_status_and_errors() {
    let mut app = app_with_agent();
    app.agent.open = true;
    let out = render(&mut app, 120, 40);
    assert!(out.contains("no status yet"), "{out}");

    app.agent.error = Some("connection refused".into());
    let out = render(&mut app, 120, 40);
    assert!(out.contains("connection refused"), "{out}");

    // Tiny-but-supported size must not panic.
    app.agent.error = None;
    app.agent.status = Some(agent_status());
    let _ = render(&mut app, 80, 24);
}

/// The host-list badge is part of the user-facing contract: glyph
/// carries the state ([agent] managed, [agent!] failed, [agent~]
/// offline-pending), colour only reinforces.
#[test]
fn managed_hosts_get_agent_badges_and_title_notice() {
    use deptui_core::agentwire::HostVerdict;
    let mut app = app_with_agent();
    app.agent_managed
        .insert("alpha".into(), HostVerdict::Offline);
    app.agent_managed.insert("beta".into(), HostVerdict::Failed);
    let out = render(&mut app, 120, 40);
    assert!(out.contains("[agent~]"), "offline badge missing: {out}");
    assert!(out.contains("[agent!]"), "failed badge missing: {out}");
    assert!(
        out.contains("agent: 1 host deploy(s) failed"),
        "title notice missing: {out}"
    );
    for (v, badge) in [
        // Pending because the host refuses us: its own glyph, not `~`.
        (HostVerdict::Denied, "[agent⊘]"),
        (HostVerdict::Stalled, "[agent⊗]"),
        (HostVerdict::Held, "[agent≠]"),
        // A paused host used to read as plain "managed and fine".
        (HostVerdict::Paused, "[agent‖]"),
        (HostVerdict::Approved, "[agent↑]"),
        (HostVerdict::Deployed, "[agent]"),
    ] {
        app.agent_managed.insert("alpha".into(), v);
        let out = render(&mut app, 120, 40);
        assert!(out.contains(badge), "{v:?} badge missing: {out}");
        assert!(!out.contains("[agent~]"), "{v:?} drawn as asleep: {out}");
    }
    // A user's own cancel is not a failure in the title notice.
    app.agent_managed
        .insert("beta".into(), HostVerdict::Cancelled);
    let out = render(&mut app, 120, 40);
    assert!(
        !out.contains("deploy(s) failed"),
        "cancel counted as failure: {out}"
    );
}

/// Q28(b): the confirm popup warns when the agent manages a host in
/// the batch and offers the one-key pause.
#[test]
fn confirm_popup_warns_about_agent_managed_hosts() {
    let mut app = app_with_agent();
    app.agent_managed.insert(
        "alpha".into(),
        deptui_core::agentwire::HostVerdict::Deployed,
    );
    app.input = InputMode::ConfirmDeploy {
        hosts: vec!["alpha".into()],
        mode: Mode::Switch,
        profile: ProfileSel::All,
    };
    let out = render(&mut app, 120, 40);
    assert!(
        out.contains("the agent auto-deploys some of these hosts"),
        "warning missing: {out}"
    );
    assert!(
        out.contains("pause the agent first"),
        "p hint missing: {out}"
    );
}

/// Unconfigured is the first-run state: `a` must show setup guidance,
/// not a dead screen — and a settings parse error must be visible.
#[test]
fn agent_view_explains_missing_and_broken_settings() {
    let mut app = App::new(".".into(), nodes());
    app.agent.open = true;
    let out = render(&mut app, 120, 40);
    assert!(out.contains("no agents configured"), "{out}");
    assert!(
        out.contains("[agents.homelab]"),
        "example snippet missing: {out}"
    );

    app.agent.settings_error = Some("config.toml: unknown field `agnets`".into());
    let out = render(&mut app, 120, 40);
    assert!(out.contains("could not be loaded"), "{out}");
    assert!(out.contains("agnets"), "parse error text missing: {out}");
}

/// The renderer rebuilds the mouse hit-test map every frame; clicks
/// resolve against exactly what was painted.
#[test]
fn draw_populates_the_mouse_map() {
    let mut app = App::new(".".into(), nodes());
    let _ = render(&mut app, 120, 40);
    let hosts = app.mouse.hosts.expect("hosts rect recorded");
    assert!(hosts.height > 0 && hosts.width > 0);
    assert!(app.mouse.job_log.is_some());
    assert!(app.mouse.toggles.is_some());
    assert!(app.mouse.commands.is_some());
    assert!(!app.mouse.toggle_items.is_empty());
    assert!(!app.mouse.command_items.is_empty());
    // Ranges are within the strip's drawable area.
    let toggles = app.mouse.toggles.unwrap();
    let max_end = app
        .mouse
        .toggle_items
        .iter()
        .map(|(_, e, _)| *e)
        .max()
        .unwrap();
    assert!(
        max_end <= (toggles.width as usize) * 2,
        "{max_end} vs {toggles:?}"
    );

    // The agent view replaces the layout — no stale main-screen rects
    // may survive into its frames.
    app.agent.open = true;
    let _ = render(&mut app, 120, 40);
    assert!(app.mouse.hosts.is_none(), "agent view must clear the map");
}

/// Profile selection renders as a set with on/off dots, not "all".
#[test]
fn profile_buttons_show_dots_and_selection_reads_as_a_set() {
    let mut app = App::new(".".into(), nodes());
    let out = render(&mut app, 120, 40);
    assert!(out.contains("s:● sys"), "sys dot on: {out}");
    assert!(out.contains("h:● home"), "home dot on: {out}");
    assert!(out.contains("system+home"), "details shows the set: {out}");
    assert!(!out.contains("switch / all"), "the word all is gone: {out}");

    app.input = InputMode::ConfirmDeploy {
        hosts: vec!["alpha".into()],
        mode: Mode::Switch,
        profile: ProfileSel::System,
    };
    let out = render(&mut app, 120, 40);
    assert!(out.contains("system"), "{out}");
}

/// The probe preflights live in the commands row now, and the row
/// packs whole buttons onto extra rows instead of clipping — every
/// button must be visible even at the 80x24 floor.
#[test]
fn command_row_shows_probe_buttons_and_never_clips() {
    for (w, h) in [(80, 24), (120, 40), (200, 50)] {
        let mut app = App::new(".".into(), nodes());
        let out = render(&mut app, w, h);
        for button in [
            "refresh", "updates", "size", "plan", "drift", "agent", "ssh",
        ] {
            assert!(out.contains(button), "{button} missing at {w}x{h}: {out}");
        }
        // Hit ranges cover every visible command, and stay within the
        // rows the packed layout produced.
        let inner = app.mouse.commands.expect("commands rect");
        let items = &app.mouse.command_items;
        assert!(
            items.len() >= 13,
            "expected all buttons hit-mapped: {items:?}"
        );
        let max_end = items.iter().map(|(_, e, _)| *e).max().unwrap();
        assert!(
            max_end <= inner.width as usize * inner.height as usize,
            "ranges exceed drawable area at {w}x{h}: {max_end} vs {inner:?}"
        );
    }
}

/// Zero-config discovery states: scanning spinner, then an honest
/// "none found" with requirements — the config file is the fallback,
/// not the prerequisite.
#[test]
fn agent_view_shows_scan_states() {
    let mut app = App::new(".".into(), nodes());
    app.agent.open = true;
    app.agent.scanning = true;
    let out = render(&mut app, 120, 40);
    assert!(out.contains("scanning this machine"), "{out}");

    app.agent.scanning = false;
    app.agent.scanned = true;
    let out = render(&mut app, 120, 40);
    assert!(out.contains("no agents found here"), "{out}");
    assert!(out.contains("r rescans"), "{out}");
}

#[test]
fn title_bar_shows_the_version() {
    let mut app = App::new(".".into(), nodes());
    let out = render(&mut app, 120, 40);
    assert!(
        out.contains(concat!("v", env!("CARGO_PKG_VERSION"))),
        "version missing from title: {out}"
    );
}

/// Drag-to-copy: the renderer captures the copyable panes' cells each
/// frame and paints the active selection as reverse video.
#[test]
fn draw_captures_copy_panes_and_highlights_the_drag() {
    use deptui::app::{CopyPane, CopySel};
    use ratatui::style::Modifier;

    let mut app = App::new(".".into(), nodes());
    log_line(&mut app, "hello from alpha", "alpha");
    let _ = render(&mut app, 120, 40);
    let (_, rect, rows) = app
        .copy_panes
        .iter()
        .find(|(p, _, _)| *p == CopyPane::JobLog)
        .expect("job log captured")
        .clone();
    assert_eq!(rows.len(), rect.height as usize);
    let flat: String = rows
        .iter()
        .map(|r| r.concat())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(flat.contains("hello from alpha"), "{flat}");

    // An active drag renders REVERSED cells inside the range.
    app.copy_sel = Some(CopySel {
        pane: CopyPane::JobLog,
        anchor: (rect.x, rect.y),
        cursor: (rect.x + 4, rect.y),
        dragged: true,
    });
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
    terminal.draw(|f| ui::draw(f, &mut app)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    assert!(
        buf[(rect.x + 2, rect.y)]
            .modifier
            .contains(Modifier::REVERSED),
        "selection not highlighted"
    );
    assert!(
        !buf[(rect.x + 20, rect.y)]
            .modifier
            .contains(Modifier::REVERSED),
        "highlight leaked past the cursor"
    );

    // Agent view captures its panes too (and drops the job log's).
    app.copy_sel = None;
    app.agent.open = true;
    let _ = render(&mut app, 120, 40);
    assert!(app
        .copy_panes
        .iter()
        .any(|(p, _, _)| *p == CopyPane::AgentWatches));
    assert!(app
        .copy_panes
        .iter()
        .any(|(p, _, _)| *p == CopyPane::AgentTail));
    assert!(!app
        .copy_panes
        .iter()
        .any(|(p, _, _)| *p == CopyPane::JobLog));
}

/// The tail must stay pinned to the bottom even when lines wrap the
/// way nix output does: a long unbroken /nix/store/… token gets moved
/// wholly onto its own rows by the word-wrapper, which a width/w
/// row estimate undercounts — each such line used to push the newest
/// rows (where Shift+V anchors) below the viewport.
#[test]
fn job_log_tail_survives_word_wrapped_store_paths() {
    let mut app = App::new(".".into(), nodes());
    for i in 0..8 {
        log_line(
            &mut app,
            &format!("copying path /nix/store/{}-{i}", "x".repeat(100)),
            "alpha",
        );
    }
    log_line(&mut app, "TAIL-MARK the newest line", "alpha");

    let out = render(&mut app, 100, 30);
    assert!(
        out.contains("TAIL-MARK"),
        "newest line clipped below the viewport: {out}"
    );

    // Shift+V anchors on that same newest line (filtered index 8 = the
    // 9th entry) — the selection must be visible immediately, not
    // after scrolling up.
    app.visual_sel = Some(VisualSel {
        mode: VisualMode::Line,
        anchor: (8, 0),
        cursor: (8, 0),
    });
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).expect("terminal");
    terminal.draw(|f| ui::draw(f, &mut app)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    let mut marked_row_has_bg = false;
    for y in 0..30u16 {
        let row: String = (0..100u16)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect();
        if row.contains("TAIL-MARK") {
            marked_row_has_bg = (0..100u16).any(|x| {
                buf[(x, y)].bg != ratatui::style::Color::Reset && buf[(x, y)].symbol() != " "
            });
        }
    }
    assert!(
        marked_row_has_bg,
        "Shift+V anchor line is not visibly selected"
    );
}
