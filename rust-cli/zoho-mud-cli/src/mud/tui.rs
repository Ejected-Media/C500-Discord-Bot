use crate::mud::commands::CommandHandler;
use crate::storage::{AuditEvent, PlayerProgress, StorageEngine, TranscriptEntry};
use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame, Terminal,
};
use std::{
    io::{self, Stdout},
    sync::Arc,
    time::Duration,
};

// Low-glare Mineral / Industrial Moss + Copper palette
const BG_PANEL: Color = Color::Rgb(18, 22, 20);
const BORDER_DIM: Color = Color::Rgb(68, 84, 76);
const BORDER_ACTIVE: Color = Color::Rgb(198, 134, 82);
const TEXT_PRIMARY: Color = Color::Rgb(224, 228, 222);
const TEXT_MUTED: Color = Color::Rgb(138, 152, 144);
const ACCENT_MOSS: Color = Color::Rgb(126, 178, 142);
const ACCENT_COPPER: Color = Color::Rgb(214, 146, 92);
const ACCENT_WARN: Color = Color::Rgb(212, 102, 92);

struct UiSnapshot {
    progress: PlayerProgress,
    pending_count: u64,
    dlq_count: u64,
    backoff_failures: u32,
    transcript: Vec<TranscriptEntry>,
    audit_events: Vec<AuditEvent>,
}

pub struct MudTui {
    storage: Arc<StorageEngine>,
    handler: Arc<CommandHandler>,
    input: String,
    status_banner: String,
    should_quit: bool,
}

impl MudTui {
    pub fn new(storage: Arc<StorageEngine>, handler: Arc<CommandHandler>) -> Self {
        Self {
            storage,
            handler,
            input: String::new(),
            status_banner: "Ready — type 'help', 'look', 'forge', 'tithe', or 'sync'.".to_string(),
            should_quit: false,
        }
    }

    pub async fn run(&mut self) -> Result<()> {
        let mut terminal = setup_terminal()?;
        let res = self.event_loop(&mut terminal).await;
        restore_terminal(&mut terminal)?;
        res
    }

    async fn event_loop(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ) -> Result<()> {
        while !self.should_quit {
            let snapshot = self.capture_snapshot()?;
            terminal.draw(|frame| self.render(frame, &snapshot))?;

            if event::poll(Duration::from_millis(120))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    self.handle_key(key.code, key.modifiers).await;
                }
            }
        }
        Ok(())
    }

    async fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        match code {
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.should_quit = true;
            }
            KeyCode::Esc => {
                self.should_quit = true;
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Enter => {
                let raw = self.input.trim().to_string();
                self.input.clear();
                if raw.eq_ignore_ascii_case("quit") || raw.eq_ignore_ascii_case("exit") {
                    self.should_quit = true;
                    return;
                }
                match self.handler.execute(&raw).await {
                    Ok(reply) => {
                        // Keep banner concise for single-viewport display
                        self.status_banner = reply.lines().next().unwrap_or("OK").to_string();
                    }
                    Err(err) => {
                        self.status_banner = format!("Error: {err}");
                    }
                }
            }
            KeyCode::Char(ch) => {
                self.input.push(ch);
            }
            _ => {}
        }
    }

    fn capture_snapshot(&self) -> Result<UiSnapshot> {
        let progress = self.storage.redb.get_progress()?;
        let (pending_count, dlq_count) = self.storage.redb.queue_counts()?;
        let backoff = self.storage.redb.get_backoff()?;
        let transcript = self.storage.fjall.recent_transcript(24)?;
        let audit_events = self.storage.fjall.recent_audit_events(16)?;

        Ok(UiSnapshot {
            progress,
            pending_count,
            dlq_count,
            backoff_failures: backoff.consecutive_failures,
            transcript,
            audit_events,
        })
    }

    fn render(&self, frame: &mut Frame, snap: &UiSnapshot) {
        let viewport = frame.area();

        // Fixed 4-band viewport layout (no outer scrolling):
        // [0] Top Room & XP HUD (3 rows)
        // [1] Main Split: MUD Transcript + Fjall Audit Stream (Fill)
        // [2] Status Feedback Strip (2 rows)
        // [3] Command Input Prompt (3 rows)
        let vertical = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(6),
                Constraint::Length(2),
                Constraint::Length(3),
            ])
            .split(viewport);

        self.render_hud(frame, vertical[0], snap);
        self.render_main_panes(frame, vertical[1], snap);
        self.render_status_strip(frame, vertical[2]);
        self.render_input(frame, vertical[3]);
    }

    fn render_hud(&self, frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
        let xp_into_level = snap.progress.xp % 100;
        let queue_color = if snap.dlq_count > 0 {
            ACCENT_WARN
        } else if snap.pending_count > 0 {
            ACCENT_COPPER
        } else {
            ACCENT_MOSS
        };

        let mut spans = vec![
            Span::styled(
                format!(" {} ", snap.progress.room),
                Style::default()
                    .fg(ACCENT_COPPER)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" | ", Style::default().fg(BORDER_DIM)),
            Span::styled(
                format!("Lv.{} ({}/100 XP)", snap.progress.level, xp_into_level),
                Style::default().fg(ACCENT_MOSS),
            ),
            Span::styled(" | ", Style::default().fg(BORDER_DIM)),
            Span::styled(
                format!("Queue: {} pend / {} DLQ", snap.pending_count, snap.dlq_count),
                Style::default().fg(queue_color),
            ),
        ];

        if snap.backoff_failures > 0 {
            spans.push(Span::styled(
                format!(" | Backoff: {}x", snap.backoff_failures),
                Style::default().fg(ACCENT_WARN),
            ));
        }

        let hud = Paragraph::new(Line::from(spans)).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_ACTIVE))
                .style(Style::default().bg(BG_PANEL))
                .title(Span::styled(
                    " ZOHO BOOKS MUD [redb+fjall] ",
                    Style::default().fg(TEXT_PRIMARY).add_modifier(Modifier::BOLD),
                )),
        );
        frame.render_widget(hud, area);
    }

    fn render_main_panes(&self, frame: &mut Frame, area: Rect, snap: &UiSnapshot) {
        // Adapt to narrow portrait screens (Termux) vs wider terminals
        let (direction, constraints) = if area.width < 72 {
            (
                Direction::Vertical,
                [Constraint::Percentage(58), Constraint::Percentage(42)],
            )
        } else {
            (
                Direction::Horizontal,
                [Constraint::Percentage(58), Constraint::Percentage(42)],
            )
        };

        let panes = Layout::default()
            .direction(direction)
            .constraints(constraints)
            .split(area);

        // Left / Top Pane: MUD Room & Command Transcript (fjall mud_transcript)
        let inner_transcript_rows = panes[0].height.saturating_sub(2) as usize;
        let visible_transcript: Vec<Line> = snap
            .transcript
            .iter()
            .rev()
            .take(inner_transcript_rows.max(1))
            .rev()
            .map(|entry| {
                Line::from(vec![
                    Span::styled(
                        format!("[{}] ", short_zone(&entry.room)),
                        Style::default().fg(ACCENT_MOSS),
                    ),
                    Span::styled(&entry.line, Style::default().fg(TEXT_PRIMARY)),
                ])
            })
            .collect();

        let transcript_widget = Paragraph::new(visible_transcript)
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER_DIM))
                    .style(Style::default().bg(BG_PANEL))
                    .title(Span::styled(
                        " Realm Transcript ",
                        Style::default().fg(TEXT_MUTED),
                    )),
            );
        frame.render_widget(transcript_widget, panes[0]);

        // Right / Bottom Pane: Zoho Sync Audit Log (fjall audit_log)
        let inner_audit_rows = panes[1].height.saturating_sub(2) as usize;
        let visible_audits: Vec<Line> = snap
            .audit_events
            .iter()
            .rev()
            .take(inner_audit_rows.max(1))
            .rev()
            .map(|ev| {
                let zoho_suffix = ev
                    .zoho_entity_id
                    .as_deref()
                    .map(|id| format!(" -> {id}"))
                    .unwrap_or_default();
                Line::from(vec![
                    Span::styled(
                        format!("#{} {:?} ", ev.seq_id, ev.kind),
                        Style::default().fg(ACCENT_COPPER),
                    ),
                    Span::styled(
                        format!("{}{}", ev.detail, zoho_suffix),
                        Style::default().fg(TEXT_MUTED),
                    ),
                ])
            })
            .collect();

        let audit_widget = Paragraph::new(visible_audits)
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(BORDER_DIM))
                    .style(Style::default().bg(BG_PANEL))
                    .title(Span::styled(
                        " Zoho Audit Stream ",
                        Style::default().fg(TEXT_MUTED),
                    )),
            );
        frame.render_widget(audit_widget, panes[1]);
    }

    fn render_status_strip(&self, frame: &mut Frame, area: Rect) {
        let strip = Paragraph::new(Line::from(vec![
            Span::styled(" > ", Style::default().fg(ACCENT_COPPER)),
            Span::styled(&self.status_banner, Style::default().fg(TEXT_PRIMARY)),
        ]))
        .wrap(Wrap { trim: true })
        .style(Style::default().bg(BG_PANEL));
        frame.render_widget(strip, area);
    }

    fn render_input(&self, frame: &mut Frame, area: Rect) {
        let prompt = Paragraph::new(Line::from(vec![
            Span::styled(
                " cast> ",
                Style::default()
                    .fg(ACCENT_MOSS)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(&self.input, Style::default().fg(TEXT_PRIMARY)),
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_ACTIVE))
                .style(Style::default().bg(BG_PANEL))
                .title(Span::styled(
                    " Command (Esc/quit to exit) ",
                    Style::default().fg(TEXT_MUTED),
                )),
        );
        frame.render_widget(prompt, area);

        // Position terminal cursor at end of input buffer
        let cursor_x = area
            .x
            .saturating_add(8)
            .saturating_add(self.input.chars().count() as u16)
            .min(area.right().saturating_sub(2));
        let cursor_y = area.y.saturating_add(1);
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn short_zone(room: &str) -> &'static str {
    match room {
        "Invoice Citadel" => "CITADEL",
        "Expense Vault" => "VAULT",
        "Ledger Sanctum" => "SANCTUM",
        _ => "REALM",
    }
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    Ok(terminal)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}
