#[cfg(feature = "tui")]
use std::io::{self, Write};
#[cfg(feature = "tui")]
use std::time::Duration;

use crate::{bytes_to_uuid_text, connect_daemon, daemon_runtime, drive_status_name, status_error};
#[cfg(feature = "tui")]
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
#[cfg(feature = "tui")]
use crossterm::execute;
#[cfg(feature = "tui")]
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
#[cfg(feature = "tui")]
use ratatui::backend::CrosstermBackend;
#[cfg(feature = "tui")]
use ratatui::layout::{Constraint, Direction, Layout, Rect};
#[cfg(feature = "tui")]
use ratatui::prelude::{Frame, Terminal};
#[cfg(feature = "tui")]
use ratatui::style::{Color, Modifier, Style};
#[cfg(feature = "tui")]
use ratatui::text::{Line, Span};
#[cfg(feature = "tui")]
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap};
#[cfg(feature = "tui")]
use remanence_api::pb;
#[cfg(feature = "tui")]
#[derive(Clone, Debug, Default)]
struct TopState {
    live: Option<pb::GetLiveStatusResponse>,
    selected_library: usize,
    show_slots: bool,
    paused: bool,
    help: bool,
}

#[cfg(feature = "tui")]
#[derive(Debug, Default)]
struct TerminalCleanupGuard {
    raw_mode_enabled: bool,
    alternate_screen_entered: bool,
}

#[cfg(feature = "tui")]
impl TerminalCleanupGuard {
    fn new() -> Self {
        Self::default()
    }

    fn mark_raw_mode_enabled(&mut self) {
        self.raw_mode_enabled = true;
    }

    fn mark_alternate_screen_entered(&mut self) {
        self.alternate_screen_entered = true;
    }

    #[cfg(test)]
    fn needs_cleanup(&self) -> bool {
        self.raw_mode_enabled || self.alternate_screen_entered
    }
}

#[cfg(feature = "tui")]
impl Drop for TerminalCleanupGuard {
    fn drop(&mut self) {
        if self.alternate_screen_entered {
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
        }
        if self.raw_mode_enabled {
            let _ = disable_raw_mode();
        }
    }
}

#[cfg(feature = "tui")]
pub(crate) fn run_top_tui(
    endpoint: &str,
    _out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::process::ExitCode {
    let result = daemon_runtime().and_then(|runtime| {
        runtime.block_on(async {
            let channel = connect_daemon(endpoint)
                .await
                .map_err(crate::DaemonClientError::from)?;
            let mut library_client = pb::library_service_client::LibraryServiceClient::new(channel);

            let mut state = TopState {
                show_slots: true,
                ..Default::default()
            };

            let mut cleanup_guard = TerminalCleanupGuard::new();
            enable_raw_mode().map_err(|error| {
                crate::DaemonClientError::client(format!("enable raw mode: {error}"))
            })?;
            cleanup_guard.mark_raw_mode_enabled();
            let mut stdout = io::stdout();
            execute!(stdout, EnterAlternateScreen).map_err(|error| {
                crate::DaemonClientError::client(format!("enter alternate screen: {error}"))
            })?;
            cleanup_guard.mark_alternate_screen_entered();
            let backend = CrosstermBackend::new(stdout);
            let mut terminal = Terminal::new(backend).map_err(|error| {
                crate::DaemonClientError::client(format!("create terminal: {error}"))
            })?;

            let loop_result = async {
                loop {
                    if !state.paused {
                        refresh_top_state(&mut library_client, &mut state).await?;
                    }
                    terminal
                        .draw(|frame| render_top(frame, &state))
                        .map_err(|error| {
                            crate::DaemonClientError::client(format!("draw top view: {error}"))
                        })?;

                    if event::poll(Duration::from_millis(250)).map_err(|error| {
                        crate::DaemonClientError::client(format!("poll terminal event: {error}"))
                    })? {
                        if let Event::Key(key) = event::read().map_err(|error| {
                            crate::DaemonClientError::client(format!(
                                "read terminal event: {error}"
                            ))
                        })? {
                            if key.kind != KeyEventKind::Press {
                                continue;
                            }
                            match key.code {
                                KeyCode::Char('q') => break,
                                KeyCode::Char('p') | KeyCode::Char(' ') => {
                                    state.paused = !state.paused
                                }
                                KeyCode::Char('s') => state.show_slots = !state.show_slots,
                                KeyCode::Char('l') => {
                                    if let Some(live) = state.live.as_ref() {
                                        if !live.libraries.is_empty() {
                                            state.selected_library =
                                                (state.selected_library + 1) % live.libraries.len();
                                        }
                                    }
                                }
                                KeyCode::Char('?') => state.help = !state.help,
                                KeyCode::Esc => state.help = false,
                                _ => {}
                            }
                        }
                    }
                }
                Ok::<(), crate::DaemonClientError>(())
            }
            .await;
            loop_result
        })
    });
    crate::finish_daemon_client_result(result, false, err)
}

#[cfg(feature = "tui")]
async fn refresh_top_state(
    library_client: &mut pb::library_service_client::LibraryServiceClient<
        tonic::transport::Channel,
    >,
    state: &mut TopState,
) -> Result<(), crate::DaemonClientError> {
    let live = library_client
        .get_live_status(pb::GetLiveStatusRequest {})
        .await
        .map_err(status_error)?
        .into_inner();
    if state.selected_library >= live.libraries.len() {
        state.selected_library = 0;
    }
    state.live = Some(live);
    Ok(())
}

#[cfg(feature = "tui")]
fn render_top(frame: &mut Frame<'_>, state: &TopState) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(
                3 + state
                    .live
                    .as_ref()
                    .map_or(0, |live| live.active_tape_io_fences.len().min(5) as u16),
            ),
            Constraint::Length(7),
            Constraint::Length(
                2 + state
                    .live
                    .as_ref()
                    .map_or(0, |l| l.closeout_debt.len().min(5) as u16),
            ),
            Constraint::Min(7),
            Constraint::Length(if state.help { 4 } else { 2 }),
        ])
        .split(area);

    render_header(frame, chunks[0], state);
    let debt = state
        .live
        .as_ref()
        .map(|live| {
            let count = live.closeout_debt.len();
            let visible = if count > 5 { 4 } else { count };
            let mut rows = live
                .closeout_debt
                .iter()
                .take(visible)
                .map(|t| {
                    format!(
                        "{} {} {} bytes since {} {}",
                        crate::or_dash(t.voltag.as_deref()),
                        bytes_to_uuid_text(&t.tape_uuid),
                        t.unprotected_bytes
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "unknown".into()),
                        crate::timestamp_value(t.unprotected_since.as_ref()),
                        crate::debt_badge(
                            t.closeout_authority_error.as_deref(),
                            t.closeout_overdue,
                            t.closeout_retry_reason.as_deref()
                        )
                    )
                })
                .collect::<Vec<_>>();
            if count > visible {
                rows.push(format!("+{} more", count - visible));
            }
            rows.join("\n")
        })
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(debt).block(
            Block::default()
                .title("Closeout debt (all tapes)")
                .borders(Borders::ALL),
        ),
        chunks[2],
    );
    render_pinned_band(frame, chunks[1], state);
    if state.show_slots {
        render_slot_grid(frame, chunks[3], state);
    } else {
        render_collapsed_slots(frame, chunks[3], state);
    }
    render_footer(frame, chunks[4], state);
}

#[cfg(feature = "tui")]
fn render_header(frame: &mut Frame<'_>, area: Rect, state: &TopState) {
    let title = match &state.live {
        Some(live) => format!(
            "rem top  fences={}  daemon {}  snapshot {}",
            live.active_tape_io_fence_count, live.daemon_epoch, live.snapshot_at_utc,
        ),
        None => "rem top".to_string(),
    };
    let mut spans = vec![Span::styled(
        title,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(health) = state
        .live
        .as_ref()
        .and_then(|live| live.library_authority_health.as_ref())
    {
        if health.status != pb::component_health::Status::Healthy as i32 {
            spans.push(Span::styled(
                format!(
                    "  authority={}{}",
                    super::component_health_name(health.status),
                    if health.status == pb::component_health::Status::ReadOnly as i32 {
                        " MOTION FENCED"
                    } else {
                        ""
                    }
                ),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }
    }
    if state.paused {
        spans.push(Span::styled(
            "   ── PAUSED ──",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let mut lines = vec![Line::from(spans)];
    if let Some(live) = &state.live {
        let visible = if live.active_tape_io_fences.len() > 5 {
            4
        } else {
            5
        };
        for fence in live.active_tape_io_fences.iter().take(visible) {
            lines.push(Line::from(format!(
                "FENCED {} {}  {}",
                fence
                    .barcode
                    .as_deref()
                    .unwrap_or(&bytes_to_uuid_text(&fence.tape_uuid)),
                fence.endpoint_key.as_deref().unwrap_or(""),
                fence.quarantine_id,
            )));
        }
        if live.active_tape_io_fences.len() > 5 {
            lines.push(Line::from(format!(
                "{} more fences; full list: rem catalog tapes --json",
                live.active_tape_io_fences.len() - visible,
            )));
        }
    }
    let paragraph = Paragraph::new(lines).block(Block::default().borders(Borders::ALL));
    frame.render_widget(paragraph, area);
}

#[cfg(feature = "tui")]
fn render_pinned_band(frame: &mut Frame<'_>, area: Rect, state: &TopState) {
    let Some(live) = state.live.as_ref() else {
        let paragraph = Paragraph::new("waiting for daemon...")
            .block(Block::default().title("Live").borders(Borders::ALL));
        frame.render_widget(paragraph, area);
        return;
    };
    let alarms = if live.alarms.is_empty() {
        "no open alarms".to_string()
    } else {
        live.alarms
            .iter()
            .map(|alarm| format!("{} [{}]", alarm.condition_key, alarm.state))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let library = live.libraries.get(
        state
            .selected_library
            .min(live.libraries.len().saturating_sub(1)),
    );
    let pending_parity = library
        .into_iter()
        .flat_map(|library| &library.drives)
        .filter_map(|drive| {
            Some(format!(
                "{} parity pending [{},{})",
                drive.loaded_tape_barcode.as_deref().unwrap_or(DASH),
                drive.open_epoch_start?,
                drive.open_epoch_end?,
            ))
        })
        .collect::<Vec<_>>()
        .join("  ");
    // A move waiting for the library (an open magazine or door) leads the
    // title so the operator sees why robotics has paused.
    let title = match library.and_then(|library| library.changer_wait.as_deref()) {
        Some(wait) => format!("{wait}  alarms: {alarms}"),
        None => format!("alarms: {alarms}"),
    };
    let rows = library
        .map(|library| {
            library
                .drives
                .iter()
                .map(|drive| {
                    let badges = drive_badges(drive);
                    let mut cells = vec![
                        Cell::from(
                            drive
                                .element_address
                                .map_or_else(|| DASH.to_string(), |bay| format!("{bay:04x}")),
                        ),
                        Cell::from(
                            drive
                                .drive_serial
                                .clone()
                                .unwrap_or_else(|| DASH.to_string()),
                        ),
                        Cell::from(
                            drive
                                .loaded_tape_barcode
                                .clone()
                                .unwrap_or_else(|| DASH.to_string()),
                        ),
                        Cell::from(mount_age_label(drive)),
                        Cell::from(format!(
                            "{} {}",
                            drive_state_glyph(drive.status),
                            drive_status_name(drive.status)
                        )),
                        // A drive nobody is measuring shows a dash, not 0.0.
                        // Those are different facts and an operator scanning
                        // this table for a stalled transfer needs to see which
                        // one they are looking at.
                        Cell::from(mib_per_second(drive.tape_io_window_feed_bytes_per_second)),
                        Cell::from(mib_per_second(
                            drive.tape_io_effective_feed_bytes_per_second,
                        )),
                        Cell::from(
                            drive
                                .unprotected_bytes
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "unknown".into()),
                        ),
                        Cell::from(
                            crate::timestamp_value(drive.unprotected_since.as_ref())
                                .as_str()
                                .unwrap_or(DASH)
                                .to_string(),
                        ),
                        Cell::from(format!(
                            "{} {}",
                            badges,
                            crate::debt_badge(
                                drive.closeout_authority_error.as_deref(),
                                drive.closeout_overdue,
                                drive.closeout_retry_reason.as_deref()
                            )
                        )),
                    ];
                    if area.width < 120 {
                        cells.drain(7..9);
                    }
                    Row::new(cells)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // Narrow terminals retain the rate columns; full debt details remain in
    // the separate list for seated and unseated tapes.
    let mut widths = vec![
        Constraint::Length(6),
        Constraint::Length(14),
        Constraint::Length(11),
        Constraint::Length(8),
        Constraint::Length(12),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(12),
        Constraint::Length(20),
        Constraint::Min(8),
    ];
    let mut headers = vec![
        "bay",
        "serial",
        "barcode",
        "age",
        "state",
        "win MB/s",
        "avg MB/s",
        "unprot bytes",
        "since",
        "badges",
    ];
    if area.width < 120 {
        widths.drain(7..9);
        headers.drain(7..9);
    }
    let table = Table::new(rows, widths).header(Row::new(headers)).block(
        Block::default()
            .title(title)
            .title_bottom(pending_parity)
            .borders(Borders::ALL),
    );
    frame.render_widget(table, area);
}

#[cfg(feature = "tui")]
fn render_slot_grid(frame: &mut Frame<'_>, area: Rect, state: &TopState) {
    let Some(live) = state.live.as_ref() else {
        return;
    };
    let library = live.libraries.get(
        state
            .selected_library
            .min(live.libraries.len().saturating_sub(1)),
    );
    let text = library
        .map(|library| {
            let mut lines = Vec::new();
            lines.push(Line::from(Span::styled(
                format!(
                    "slots for {}",
                    library
                        .library
                        .as_ref()
                        .map(|lib| lib.library_serial.as_str())
                        .unwrap_or("<unknown>")
                ),
                Style::default().add_modifier(Modifier::BOLD),
            )));
            for slot in &library.slots {
                lines.push(Line::from(format!(
                    "{:04x}  {}  {}",
                    slot.element_address,
                    slot.voltag.as_deref().unwrap_or(DASH),
                    slot.tape_uuid
                        .as_deref()
                        .map_or_else(|| DASH.to_string(), bytes_to_uuid_text)
                )));
            }
            lines
        })
        .unwrap_or_else(|| vec![Line::from("no library selected")]);
    let paragraph = Paragraph::new(text)
        .block(Block::default().title("Slot Grid").borders(Borders::ALL))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);
}

#[cfg(feature = "tui")]
fn render_collapsed_slots(frame: &mut Frame<'_>, area: Rect, _state: &TopState) {
    let paragraph = Paragraph::new("slot grid collapsed")
        .block(Block::default().title("Slot Grid").borders(Borders::ALL));
    frame.render_widget(paragraph, area);
}

#[cfg(feature = "tui")]
fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &TopState) {
    let text = if state.help {
        vec![
            Line::from("q quit   l next library   s toggle slots   p pause   ? help"),
            Line::from("drive detail stays in `rem drive show`"),
        ]
    } else {
        vec![Line::from(
            "q quit   l next library   s toggle slots   p pause   ? help",
        )]
    };
    let paragraph = Paragraph::new(text).block(Block::default().borders(Borders::ALL));
    frame.render_widget(paragraph, area);
}

#[cfg(feature = "tui")]
fn drive_state_glyph(value: i32) -> &'static str {
    match value {
        1 => "I",
        2 => "L",
        3 => "B",
        4 => "U",
        5 => "C",
        6 => "F",
        _ => "?",
    }
}

/// What an unknown value looks like in every table this file draws.
#[cfg(feature = "tui")]
const DASH: &str = "-";

/// Render a byte rate in MiB/s, or a dash when the rate was never measured.
#[cfg(feature = "tui")]
fn mib_per_second(bytes_per_second: Option<u64>) -> String {
    bytes_per_second.map_or_else(
        || DASH.to_string(),
        |rate| format!("{:.1}", rate as f64 / 1_048_576.0),
    )
}

#[cfg(feature = "tui")]
fn drive_badges(drive: &pb::Drive) -> String {
    let mut badges = Vec::new();
    if drive.fenced.unwrap_or(false) {
        badges.push("fenced");
    }
    // An unknown cleaning schedule earns no badge: a badge is an assertion, and
    // "nobody asked the catalog" is not something to assert on a status line.
    let cleaning_due = drive.cleaning_due.as_deref().unwrap_or("none");
    if !cleaning_due.is_empty() && cleaning_due != "none" {
        badges.push(cleaning_due);
    }
    badges.extend(drive.active_alert_names.iter().map(String::as_str));
    if badges.is_empty() {
        "-".to_string()
    } else {
        badges.join(",")
    }
}

#[cfg(feature = "tui")]
fn mount_age_label(drive: &pb::Drive) -> String {
    // Absent barcode: nothing seated, so nothing to age. Absent age with a
    // barcode present: something IS seated but this daemon did not see it
    // arrive -- also a dash, because any number here would be invented.
    let Some(seconds) = drive.mount_age_seconds else {
        return DASH.to_string();
    };
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

#[cfg(feature = "tui")]
#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use uuid::Uuid;

    fn sample_response() -> pb::GetLiveStatusResponse {
        pb::GetLiveStatusResponse {
            readiness_holds: None,
            library_authority_health: None,
            closeout_debt: Vec::new(),
            active_tape_io_fence_count: 0,
            active_tape_io_fences: Vec::new(),
            libraries: vec![pb::LibraryState {
                library: Some(pb::Library {
                    library_serial: "MAINLIB".to_string(),
                    vendor: "HPE".to_string(),
                    product: "MSL".to_string(),
                    product_revision: "6.40".to_string(),
                    library_uuid: Uuid::from_u128(1).as_bytes().to_vec(),
                }),
                drives: vec![pb::Drive {
                    element_address: Some(0x0100),
                    drive_serial: Some("DRV-01".to_string()),
                    host_device_path: Some("/dev/sg1".to_string()),
                    vendor: Some("HPE".to_string()),
                    product: Some("LTO".to_string()),
                    loaded_tape_uuid: Some(Uuid::from_u128(2).as_bytes().to_vec()),
                    status: pb::drive::Status::DriveStatusCleaning as i32,
                    drive_uuid: Some(Uuid::from_u128(3).as_bytes().to_vec()),
                    cleaning_due: Some("now".to_string()),
                    fenced: Some(true),
                    lifetime_read_bytes: Some(1_048_576),
                    lifetime_write_bytes: Some(2_097_152),
                    counter_epoch: Some(42),
                    session_id: Some(Uuid::from_u128(4).as_bytes().to_vec()),
                    active_alert_names: vec!["cleaning".to_string()],
                    loaded_tape_barcode: Some("CLN001".to_string()),
                    mount_age_seconds: Some(83),
                    tape_io_window_feed_bytes_per_second: Some(304 * 1024 * 1024),
                    tape_io_effective_feed_bytes_per_second: Some(13 * 1024 * 1024),
                    ..Default::default()
                }],
                slots: vec![pb::Slot {
                    element_address: 0x0200,
                    voltag: Some("CLN001".to_string()),
                    tape_uuid: Some(Uuid::from_u128(2).as_bytes().to_vec()),
                }],
                import_export_ports: Vec::new(),
                last_inventory_at: Some(prost_types::Timestamp {
                    seconds: 1,
                    nanos: 0,
                }),
                managed: "rem".to_string(),
                changer_wait: None,
            }],
            operations: vec![pb::OperationRef {
                operation_id: Uuid::from_u128(5).as_bytes().to_vec(),
            }],
            alarms: vec![pb::Alarm {
                alarm_id: 1,
                condition_key: "kind:scope".to_string(),
                kind: "kind".to_string(),
                severity: "warning".to_string(),
                state: "open".to_string(),
                first_seen_utc: Some(prost_types::Timestamp {
                    seconds: 1,
                    nanos: 0,
                }),
                last_seen_utc: Some(prost_types::Timestamp {
                    seconds: 1,
                    nanos: 0,
                }),
                acked_by: String::new(),
                acked_at_utc: None,
                detail: String::new(),
            }],
            snapshot_at_utc: "2026-07-04T00:00:00Z".to_string(),
            daemon_epoch: 17,
            drive_assignments: Vec::new(),
        }
    }

    #[test]
    fn renders_pinned_band_and_paused_banner() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = TopState {
            live: Some(sample_response()),
            show_slots: true,
            paused: true,
            help: true,
            ..Default::default()
        };
        state.live.as_mut().unwrap().libraries[0].drives[0].open_epoch_start = Some(128);
        state.live.as_mut().unwrap().libraries[0].drives[0].open_epoch_end = Some(131);
        terminal
            .draw(|frame| render_top(frame, &state))
            .expect("draw");
        let buffer = terminal.backend_mut().buffer();
        let text = buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("PAUSED"));
        assert!(text.contains("win MB/s"));
        assert!(text.contains("avg MB/s"));
        assert!(text.contains("DRV-01"));
        assert!(text.contains("CLN001"));
        assert!(text.contains("1m23s"));
        assert!(text.contains("parity pending [128,131)"));
    }

    #[test]
    fn live_status_header_exposes_motion_fence() {
        let mut response = sample_response();
        response.alarms.clear();
        response.library_authority_health = Some(pb::ComponentHealth {
            component: "library_authority".into(),
            status: pb::component_health::Status::ReadOnly as i32,
            other_status: String::new(),
        });
        let state = TopState {
            live: Some(response),
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(180, 30)).unwrap();
        terminal.draw(|f| render_top(f, &state)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(text.contains("authority=read_only MOTION FENCED"), "{text}");
    }

    #[test]
    fn b7_fix_tui_caps_debt_band_and_shows_barcode_and_error() {
        let mut response = sample_response();
        response.closeout_debt = (0..30)
            .map(|i| pb::Tape {
                tape_uuid: vec![i; 16],
                voltag: Some(format!("DEBT{i:02}L9")),
                closeout_authority_error: Some("unreadable log".into()),
                ..Default::default()
            })
            .collect();
        let state = TopState {
            live: Some(response),
            show_slots: true,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(180, 30)).unwrap();
        terminal.draw(|f| render_top(f, &state)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        for expected in ["DEBT00L9", "DEBT?", "unreadable log", "+26 more", "CLN001"] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("DEBT04L9"));
    }

    #[test]
    fn b7_tui_lists_unseated_overdue_debt() {
        let response = pb::GetLiveStatusResponse {
            library_authority_health: None,
            closeout_debt: vec![pb::Tape {
                tape_uuid: vec![1; 16],
                unprotected_bytes: Some(786432),
                closeout_due: Some(true),
                closeout_overdue: Some(true),
                unprotected_since: Some(prost_types::Timestamp {
                    seconds: 0,
                    nanos: 0,
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let state = TopState {
            live: Some(response),
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
        terminal.draw(|f| render_top(f, &state)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(text.contains("Closeout debt"));
        assert!(text.contains("OVERDUE"));
        assert!(text.contains("786432"));
    }

    #[test]
    fn renders_a_library_wait_in_the_pinned_band() {
        let mut response = sample_response();
        response.libraries[0].changer_wait = Some(
            "waiting for library: medium magazine removed (02/3b/12); move 0x0100 -> 0x0200; 12s of 600s"
                .to_string(),
        );
        let state = TopState {
            live: Some(response),
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(140, 24)).unwrap();
        terminal.draw(|frame| render_top(frame, &state)).unwrap();
        let text = terminal
            .backend_mut()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            text.contains("waiting for library: medium magazine removed"),
            "{text}"
        );
        assert!(text.contains("alarms:"), "{text}");
    }

    /// Fence identities remain visible on an ordinary terminal, below the status row.
    #[test]
    fn renders_fence_scopes_on_separate_rows() {
        let mut response = sample_response();
        response.active_tape_io_fence_count = 2;
        response.active_tape_io_fences = vec![
            pb::TapeIoFence {
                barcode: Some("DATA001".into()),
                quarantine_id: "tioq-tape".into(),
                ..Default::default()
            },
            pb::TapeIoFence {
                endpoint_key: Some("MAINLIB:256".into()),
                quarantine_id: "tioq-drive".into(),
                ..Default::default()
            },
        ];
        let state = TopState {
            live: Some(response),
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render_top(frame, &state)).unwrap();
        let text = terminal
            .backend_mut()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for expected in [
            "fences=2",
            "DATA001",
            "MAINLIB:256",
            "tioq-tape",
            "tioq-drive",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
    }

    #[test]
    fn terminal_cleanup_guard_tracks_entered_modes() {
        let mut guard = TerminalCleanupGuard::new();
        assert!(!guard.needs_cleanup());
        guard.mark_raw_mode_enabled();
        assert!(guard.needs_cleanup());
        guard.mark_alternate_screen_entered();
        assert!(guard.needs_cleanup());
    }

    #[test]
    fn mount_age_labels_loaded_and_empty_bays() {
        let drive = &sample_response().libraries[0].drives[0];
        assert_eq!(mount_age_label(drive), "1m23s");
        assert_eq!(mount_age_label(&pb::Drive::default()), "-");
    }
}
