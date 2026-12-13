use crate::terminal::{
    TerminalIdentity, attach_tui_client_lock, dismiss_session, is_session_active,
    list_terminal_sessions,
};
use crate::types::{JobEntry, JobState, JobsFile, ResultsFile, SessionRegistryEntry};
use crate::util::{format_elapsed_ms, now_ms};
use ratatui::crossterm::cursor::MoveTo;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::{Frame, Terminal, backend::CrosstermBackend};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const WAIT_SPINNER: &[&str] = &["◌", "◔", "◑", "◕"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogViewMode {
    Combined,
    Job,
}

#[derive(Debug, Clone)]
struct Osc8LinkRegion {
    row: u16,
    col_start: u16,
    col_end: u16,
    abs_path: String,
    style: Style,
}

struct TabSessionState {
    entry: SessionRegistryEntry,
    jobs_file: Option<JobsFile>,
    results_file: Option<ResultsFile>,
    selected_job: usize,
    job_scroll: usize,
    log_mode: LogViewMode,
    wrap: bool,
    follow: bool,
    log_scroll_from_top: usize,
    horiz_scroll: usize,
    ctrl_stream: Option<UnixStream>,
    _attach_lock: Option<File>,
    last_refresh: Instant,
}

impl TabSessionState {
    fn new(entry: SessionRegistryEntry) -> Self {
        let attach_lock = attach_tui_client_lock(&entry.log_dir);
        let ctrl_stream = UnixStream::connect(entry.log_dir.join(".ctrl.sock"))
            .ok()
            .inspect(|s| {
                let _ = s.set_nonblocking(true);
            });
        let mut st = Self {
            entry,
            jobs_file: None,
            results_file: None,
            selected_job: 0,
            job_scroll: 0,
            log_mode: LogViewMode::Combined,
            wrap: true,
            follow: true,
            log_scroll_from_top: 0,
            horiz_scroll: 0,
            ctrl_stream,
            _attach_lock: attach_lock,
            last_refresh: Instant::now() - Duration::from_secs(10),
        };
        st.reload_metadata();
        st
    }

    fn reload_metadata(&mut self) {
        if let Ok(bytes) = fs::read(&self.entry.jobs_json)
            && let Ok(jf) = serde_json::from_slice::<JobsFile>(&bytes)
        {
            if self.selected_job >= jf.jobs.len() && !jf.jobs.is_empty() {
                self.selected_job = jf.jobs.len() - 1;
            }
            self.jobs_file = Some(jf);
        }
        if let Ok(bytes) = fs::read(&self.entry.results_json)
            && let Ok(rf) = serde_json::from_slice::<ResultsFile>(&bytes)
        {
            self.results_file = Some(rf);
        }
        self.last_refresh = Instant::now();
    }

    fn is_completed(&self) -> bool {
        if self.results_file.is_some() {
            return true;
        }
        if let Some(ref jf) = self.jobs_file
            && jf.finished_at_ms.is_some()
        {
            return true;
        }
        !is_session_active(&self.entry.log_dir)
    }

    fn send_cancel(&mut self) {
        if self.ctrl_stream.is_none()
            && let Ok(s) = UnixStream::connect(self.entry.log_dir.join(".ctrl.sock"))
        {
            let _ = s.set_nonblocking(true);
            self.ctrl_stream = Some(s);
        }
        if let Some(ref mut s) = self.ctrl_stream {
            let _ = s.write_all(b"CANCEL\n");
            let _ = s.flush();
        }
    }

    fn drain_socket_updates(&mut self) -> bool {
        let mut got = false;
        if self.ctrl_stream.is_none()
            && !self.is_completed()
            && let Ok(s) = UnixStream::connect(self.entry.log_dir.join(".ctrl.sock"))
        {
            let _ = s.set_nonblocking(true);
            self.ctrl_stream = Some(s);
        }
        if let Some(ref mut s) = self.ctrl_stream {
            let mut buf = [0u8; 256];
            loop {
                match s.read(&mut buf) {
                    Ok(0) => {
                        self.ctrl_stream = None;
                        got = true;
                        break;
                    }
                    Ok(_) => {
                        got = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        self.ctrl_stream = None;
                        break;
                    }
                }
            }
        }
        got
    }

    fn active_log_path_and_cmd(&self) -> (PathBuf, String) {
        let fallback_log = self.entry.log_dir.join("combined.log");
        let fallback_cmd = self.entry.invoking_cmd.clone();
        let Some(ref jf) = self.jobs_file else {
            return (fallback_log, fallback_cmd);
        };
        match self.log_mode {
            LogViewMode::Combined => (
                self.entry.log_dir.join("combined.log"),
                jf.invoking_cmd.clone(),
            ),
            LogViewMode::Job => {
                if let Some(job) = jf.jobs.get(self.selected_job) {
                    let path = if job.log_path.exists() {
                        job.log_path.clone()
                    } else if job.agg_log_path.exists() {
                        job.agg_log_path.clone()
                    } else {
                        job.log_path.clone()
                    };
                    (path, job.cmd_display.clone())
                } else {
                    (fallback_log, fallback_cmd)
                }
            }
        }
    }
}

#[derive(Default)]
struct HitBoxes {
    back_btn: Rect,
    tabs: Vec<(Rect, usize)>,
    job_rows: Vec<(Rect, usize)>,
    jobs_pane: Rect,
    log_pane: Rect,
    log_inner: Rect,
    combined_btn: Rect,
    job_btn: Rect,
    wrap_btn: Rect,
    follow_btn: Rect,
    h_scrollbar: Option<(Rect, usize)>, // (bar_rect, max_horiz_scroll)
}

pub fn run_tui_dashboard(
    term_id: &TerminalIdentity,
    initial_session_dir: Option<&Path>,
) -> io::Result<()> {
    let mut entries = list_terminal_sessions(&term_id.key)?;
    if let Some(init_dir) = initial_session_dir
        && !entries.iter().any(|e| e.log_dir == init_dir)
        && let Ok(bytes) = fs::read(init_dir.join("jobs.json"))
        && let Ok(jf) = serde_json::from_slice::<JobsFile>(&bytes)
    {
        entries.push(SessionRegistryEntry {
            session_id: jf.session_id,
            session_name: jf.session_name,
            log_dir: jf.log_dir.clone(),
            jobs_json: jf.log_dir.join("jobs.json"),
            results_json: jf.log_dir.join("results.json"),
            cwd: jf.cwd,
            invoking_cmd: jf.invoking_cmd,
            coordinator_pid: jf.coordinator_pid,
            coordinator_start_time: jf.coordinator_start_time,
            started_at_ms: jf.started_at_ms,
            dismissed: false,
        });
    }

    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No active or un-dismissed sessions registered for this terminal",
        ));
    }

    let mut tabs: Vec<TabSessionState> = entries.into_iter().map(TabSessionState::new).collect();
    let mut active_tab = if let Some(init_dir) = initial_session_dir {
        tabs.iter()
            .position(|t| t.entry.log_dir == init_dir)
            .unwrap_or(tabs.len() - 1)
    } else {
        tabs.len() - 1
    };

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let res = tui_event_loop(&mut terminal, &mut tabs, &mut active_tab, term_id);

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    res
}

fn tui_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    tabs: &mut Vec<TabSessionState>,
    active_tab: &mut usize,
    term_id: &TerminalIdentity,
) -> io::Result<()> {
    let mut tick: usize = 0;
    let mut dragging_hscroll: Option<usize> = None;
    let mut last_hitboxes;

    loop {
        if tabs.is_empty() {
            break;
        }
        if *active_tab >= tabs.len() {
            *active_tab = tabs.len() - 1;
        }

        // Poll socket updates and periodic refresh
        for (idx, tab) in tabs.iter_mut().enumerate() {
            let sock_updated = tab.drain_socket_updates();
            let interval = if idx == *active_tab && !tab.is_completed() {
                Duration::from_millis(120)
            } else {
                Duration::from_millis(500)
            };
            if sock_updated || tab.last_refresh.elapsed() >= interval {
                tab.reload_metadata();
            }
        }

        let mut osc8_links: Vec<Osc8LinkRegion> = Vec::new();
        let mut hitboxes = HitBoxes::default();
        let show_tabs = tabs.len() > 1;

        terminal.draw(|frame| {
            let tab_titles: Vec<(String, bool)> = tabs
                .iter()
                .map(|t| {
                    (
                        format!("{}.{}", t.entry.session_name, t.entry.coordinator_pid),
                        !t.is_completed(),
                    )
                })
                .collect();

            render_dashboard(
                frame,
                &mut tabs[*active_tab],
                &tab_titles,
                *active_tab,
                show_tabs,
                tick,
                &mut hitboxes,
                &mut osc8_links,
            );
        })?;

        // Emit OSC 8 hyperlinks directly onto the terminal cells
        if !osc8_links.is_empty() {
            let mut out = io::stdout();
            for link in &osc8_links {
                emit_osc8_region(&mut out, terminal.current_buffer_mut(), link)?;
            }
            let _ = out.flush();
        }

        last_hitboxes = hitboxes;
        tick = tick.wrapping_add(1);

        // Input handling (short wait so spinner / live stopwatch stay smooth when running)
        let wait_ms = if !tabs[*active_tab].is_completed() {
            60
        } else {
            200
        };

        if event::poll(Duration::from_millis(wait_ms))? {
            while event::poll(Duration::from_millis(0))? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        let tab = &mut tabs[*active_tab];
                        if key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            tab.send_cancel();
                            continue;
                        }
                        match key.code {
                            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                                return Ok(());
                            }
                            KeyCode::Enter => {
                                if tab.is_completed() {
                                    let sid = tab.entry.session_id.clone();
                                    let _ = dismiss_session(&term_id.key, &sid);
                                    tabs.remove(*active_tab);
                                    if tabs.is_empty() {
                                        return Ok(());
                                    }
                                    if *active_tab >= tabs.len() {
                                        *active_tab = tabs.len() - 1;
                                    }
                                    break;
                                }
                            }
                            KeyCode::Tab | KeyCode::Char(']') => {
                                if tabs.len() > 1 {
                                    *active_tab = (*active_tab + 1) % tabs.len();
                                }
                            }
                            KeyCode::BackTab | KeyCode::Char('[') => {
                                if tabs.len() > 1 {
                                    *active_tab = (*active_tab + tabs.len() - 1) % tabs.len();
                                }
                            }
                            KeyCode::Char('c') | KeyCode::Char('C') => {
                                tab.log_mode = LogViewMode::Combined;
                                tab.follow = true;
                            }
                            KeyCode::Char('j') | KeyCode::Char('J') => {
                                tab.log_mode = LogViewMode::Job;
                                tab.follow = true;
                            }
                            KeyCode::Char('w') | KeyCode::Char('W') => {
                                tab.wrap = !tab.wrap;
                                if tab.wrap {
                                    tab.horiz_scroll = 0;
                                }
                            }
                            KeyCode::Char('f') | KeyCode::Char('F') => {
                                tab.follow = !tab.follow;
                            }
                            KeyCode::Up => {
                                if let Some(ref jf) = tab.jobs_file
                                    && !jf.jobs.is_empty()
                                    && tab.selected_job > 0
                                {
                                    tab.selected_job -= 1;
                                    if tab.selected_job < tab.job_scroll {
                                        tab.job_scroll = tab.selected_job;
                                    }
                                }
                            }
                            KeyCode::Down => {
                                if let Some(ref jf) = tab.jobs_file
                                    && tab.selected_job + 1 < jf.jobs.len()
                                {
                                    tab.selected_job += 1;
                                }
                            }
                            KeyCode::PageUp => {
                                tab.follow = false;
                                tab.log_scroll_from_top =
                                    tab.log_scroll_from_top.saturating_sub(10);
                            }
                            KeyCode::PageDown => {
                                tab.log_scroll_from_top =
                                    tab.log_scroll_from_top.saturating_add(10);
                            }
                            KeyCode::Left => {
                                if !tab.wrap {
                                    tab.horiz_scroll = tab.horiz_scroll.saturating_sub(4);
                                }
                            }
                            KeyCode::Right if !tab.wrap => {
                                tab.horiz_scroll = tab.horiz_scroll.saturating_add(4);
                            }
                            _ => {}
                        }
                    }
                    Event::Mouse(m) => {
                        let col = m.column;
                        let row = m.row;
                        let tab = &mut tabs[*active_tab];

                        match m.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                dragging_hscroll = None;
                                if rect_contains(last_hitboxes.back_btn, col, row) {
                                    return Ok(());
                                }
                                if let Some((_, idx)) = last_hitboxes
                                    .tabs
                                    .iter()
                                    .find(|(r, _)| rect_contains(*r, col, row))
                                {
                                    *active_tab = *idx;
                                    break;
                                }
                                if rect_contains(last_hitboxes.combined_btn, col, row) {
                                    tab.log_mode = LogViewMode::Combined;
                                    tab.follow = true;
                                    continue;
                                }
                                if rect_contains(last_hitboxes.job_btn, col, row) {
                                    tab.log_mode = LogViewMode::Job;
                                    tab.follow = true;
                                    continue;
                                }
                                if rect_contains(last_hitboxes.wrap_btn, col, row) {
                                    tab.wrap = !tab.wrap;
                                    if tab.wrap {
                                        tab.horiz_scroll = 0;
                                    }
                                    continue;
                                }
                                if rect_contains(last_hitboxes.follow_btn, col, row) {
                                    tab.follow = !tab.follow;
                                    continue;
                                }
                                if let Some((bar_rect, max_hs)) = last_hitboxes.h_scrollbar
                                    && rect_contains(bar_rect, col, row)
                                    && bar_rect.width > 1
                                    && max_hs > 0
                                {
                                    let bar_width = bar_rect.width as usize;
                                    let thumb_width =
                                        horizontal_thumb_width(bar_rect.width, max_hs);
                                    let rel = col.saturating_sub(bar_rect.x) as usize;
                                    let thumb_pos = horizontal_thumb_position(
                                        tab.horiz_scroll,
                                        max_hs,
                                        bar_width,
                                        thumb_width,
                                    );
                                    if rel >= thumb_pos && rel < thumb_pos + thumb_width {
                                        dragging_hscroll = Some(rel - thumb_pos);
                                    } else {
                                        let max_thumb_pos = bar_width - thumb_width;
                                        let new_thumb_pos =
                                            rel.saturating_sub(thumb_width / 2).min(max_thumb_pos);
                                        tab.horiz_scroll = horizontal_scroll_from_thumb(
                                            new_thumb_pos,
                                            max_hs,
                                            bar_width,
                                            thumb_width,
                                        );
                                        dragging_hscroll = Some(rel - new_thumb_pos);
                                    }
                                    continue;
                                }
                                if let Some((_, j_idx)) = last_hitboxes
                                    .job_rows
                                    .iter()
                                    .find(|(r, _)| rect_contains(*r, col, row))
                                {
                                    tab.selected_job = *j_idx;
                                    tab.log_mode = LogViewMode::Job;
                                    tab.follow = true;
                                    tab.log_scroll_from_top = 0;
                                }
                            }
                            MouseEventKind::Drag(MouseButton::Left)
                                if let Some(drag_offset) = dragging_hscroll =>
                            {
                                if let Some((bar_rect, max_hs)) = last_hitboxes.h_scrollbar
                                    && bar_rect.width > 1
                                    && max_hs > 0
                                {
                                    let bar_width = bar_rect.width as usize;
                                    let thumb_width =
                                        horizontal_thumb_width(bar_rect.width, max_hs);
                                    let clamped =
                                        col.clamp(bar_rect.x, bar_rect.x + bar_rect.width - 1);
                                    let rel = clamped.saturating_sub(bar_rect.x) as usize;
                                    let max_thumb_pos = bar_width - thumb_width;
                                    let thumb_pos =
                                        rel.saturating_sub(drag_offset).min(max_thumb_pos);
                                    tab.horiz_scroll = horizontal_scroll_from_thumb(
                                        thumb_pos,
                                        max_hs,
                                        bar_width,
                                        thumb_width,
                                    );
                                }
                            }
                            MouseEventKind::Up(MouseButton::Left) => {
                                dragging_hscroll = None;
                            }
                            MouseEventKind::ScrollUp => {
                                if rect_contains(last_hitboxes.jobs_pane, col, row) {
                                    tab.job_scroll = tab.job_scroll.saturating_sub(1);
                                } else if rect_contains(last_hitboxes.log_pane, col, row) {
                                    tab.follow = false;
                                    tab.log_scroll_from_top =
                                        tab.log_scroll_from_top.saturating_sub(3);
                                }
                            }
                            MouseEventKind::ScrollDown => {
                                if rect_contains(last_hitboxes.jobs_pane, col, row) {
                                    if let Some(ref jf) = tab.jobs_file
                                        && tab.job_scroll + 1 < jf.jobs.len()
                                    {
                                        tab.job_scroll += 1;
                                    }
                                } else if rect_contains(last_hitboxes.log_pane, col, row) {
                                    tab.log_scroll_from_top =
                                        tab.log_scroll_from_top.saturating_add(3);
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
    r.width > 0
        && r.height > 0
        && col >= r.x
        && col < r.x.saturating_add(r.width)
        && row >= r.y
        && row < r.y.saturating_add(r.height)
}

#[allow(clippy::too_many_arguments)]
fn render_dashboard(
    frame: &mut Frame,
    tab: &mut TabSessionState,
    tab_titles: &[(String, bool)],
    active_tab: usize,
    show_tabs: bool,
    tick: usize,
    hitboxes: &mut HitBoxes,
    osc8_links: &mut Vec<Osc8LinkRegion>,
) {
    let area = frame.area();
    if area.width < 20 || area.height < 6 {
        render_compact_tiny(frame, area, tab, tick);
        return;
    }

    let mut constraints = Vec::new();
    if show_tabs {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(2)); // Header
    constraints.push(Constraint::Min(4)); // Main area
    constraints.push(Constraint::Length(1)); // Shortcut guide

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut chunk_idx = 0;
    if show_tabs {
        render_tab_bar(frame, chunks[chunk_idx], tab_titles, active_tab, hitboxes);
        chunk_idx += 1;
    }

    render_header(frame, chunks[chunk_idx], tab, tick, hitboxes);
    chunk_idx += 1;

    let main_area = chunks[chunk_idx];
    let footer_area = *chunks.last().expect("shortcut guide layout chunk");
    if main_area.width < 60 || main_area.height < 8 {
        // Compact view on narrow/short terminals
        render_jobs_pane(frame, main_area, tab, tick, hitboxes);
        render_shortcut_guide(frame, footer_area);
        return;
    }

    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(main_area);

    hitboxes.jobs_pane = panes[0];
    hitboxes.log_pane = panes[1];

    render_jobs_pane(frame, panes[0], tab, tick, hitboxes);
    render_log_pane(frame, panes[1], tab, hitboxes, osc8_links);
    render_shortcut_guide(frame, footer_area);
}

fn render_compact_tiny(frame: &mut Frame, area: Rect, tab: &TabSessionState, tick: usize) {
    if area.height == 0 {
        return;
    }
    let footer = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
    render_shortcut_guide(frame, footer);

    let content = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(1));
    if content.height == 0 {
        return;
    }
    let (status, ran, total, succ, err, skip, cached, elapsed) = compute_summary_stats(tab);
    let (status_label, status_color) = match status {
        "Pending" => (
            format!("{} [PENDING]", WAIT_SPINNER[tick % WAIT_SPINNER.len()]),
            Color::DarkGray,
        ),
        "Running" => (
            format!("{} [RUNNING]", SPINNER[tick % SPINNER.len()]),
            Color::Blue,
        ),
        "Success" => ("[SUCCESS]".to_string(), Color::Green),
        "Cancelled" => ("[CANCELLED]".to_string(), Color::Yellow),
        _ => ("[ERROR]".to_string(), Color::Red),
    };
    let line1 = Line::from(vec![
        Span::styled(
            status_label,
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            " {}/{} ({})",
            ran,
            total,
            format_elapsed_ms(elapsed)
        )),
    ]);
    let line2 = Line::from(vec![
        Span::raw(format!("ok:{} ", succ)),
        Span::styled(format!("err:{} ", err), Style::default().fg(Color::Red)),
        Span::raw(format!("skip:{} cache:{}", skip, cached)),
    ]);
    let lines = if content.height > 1 {
        vec![line1, line2]
    } else {
        vec![line1]
    };
    frame.render_widget(Paragraph::new(lines), content);
}

fn render_shortcut_guide(frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let guide = "↑/↓ jobs  C/J view  W wrap  F follow  PgUp/Dn scroll  Tab/[/] tabs  Q/Esc back  Enter dismiss when done";
    let guide = truncate_ellipsis(guide, area.width as usize);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            guide,
            Style::default().fg(Color::DarkGray),
        ))),
        area,
    );
}

fn render_tab_bar(
    frame: &mut Frame,
    area: Rect,
    tab_titles: &[(String, bool)],
    active_tab: usize,
    hitboxes: &mut HitBoxes,
) {
    let mut spans = Vec::new();
    let mut x = area.x;
    let tab_count = tab_titles.len().max(1);
    let tab_slot_width = (area.width as usize).div_ceil(tab_count);
    for (idx, (title, running)) in tab_titles.iter().enumerate() {
        let slot_width = if idx + 1 == tab_titles.len() {
            area.x.saturating_add(area.width).saturating_sub(x) as usize
        } else {
            tab_slot_width
        };
        let label_overhead = if *running { 4 } else { 3 };
        let title = truncate_tab_title(title, slot_width.saturating_sub(label_overhead));
        let label = if *running {
            format!(" {}* ", title)
        } else {
            format!(" {} ", title)
        };
        let style = if idx == active_tab {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray).bg(Color::DarkGray)
        };
        let w = label.chars().count() as u16;
        hitboxes.tabs.push((Rect::new(x, area.y, w, 1), idx));
        x = x.saturating_add(w + 1);
        spans.push(Span::styled(label, style));
        spans.push(Span::raw(" "));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn truncate_tab_title(title: &str, max_chars: usize) -> String {
    let char_count = title.chars().count();
    if char_count <= max_chars {
        return title.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }

    let Some((session_name, pid)) = title.rsplit_once('.') else {
        return truncate_ellipsis(title, max_chars);
    };
    let suffix = format!(".{}", pid);
    let suffix_len = suffix.chars().count();
    if max_chars <= suffix_len {
        return truncate_ellipsis(&suffix, max_chars);
    }

    let prefix_len = max_chars - suffix_len - 1;
    let prefix: String = session_name.chars().take(prefix_len).collect();
    format!("{}…{}", prefix, suffix)
}

fn compute_summary_stats(
    tab: &TabSessionState,
) -> (&'static str, usize, usize, usize, usize, usize, usize, u64) {
    let now = now_ms();
    let Some(ref jf) = tab.jobs_file else {
        return ("Pending", 0, 0, 0, 0, 0, 0, 0);
    };
    let mut ran = 0usize;
    let mut succ = 0usize;
    let mut err = 0usize;
    let mut skip = 0usize;
    let mut cached = 0usize;
    for j in &jf.jobs {
        if j.state.is_terminal() {
            ran += 1;
        }
        match j.state {
            JobState::Succeeded => succ += 1,
            JobState::Failed | JobState::Blocked | JobState::Cancelled => err += 1,
            JobState::Skipped => skip += 1,
            JobState::Cached => cached += 1,
            _ => {}
        }
    }
    let total = jf.jobs.len();
    let elapsed = jf
        .finished_at_ms
        .unwrap_or(now)
        .saturating_sub(jf.started_at_ms);
    let status = if jf.finished_at_ms.is_none() && !tab.is_completed() {
        if jf.jobs.iter().all(|job| job.state == JobState::Pending) {
            "Pending"
        } else {
            "Running"
        }
    } else if jf.status == "succeeded" {
        "Success"
    } else if jf.status == "cancelled" {
        "Cancelled"
    } else {
        "Failed"
    };
    (status, ran, total, succ, err, skip, cached, elapsed)
}

fn render_header(
    frame: &mut Frame,
    area: Rect,
    tab: &TabSessionState,
    tick: usize,
    hitboxes: &mut HitBoxes,
) {
    let (status, ran, total, succ, err, skip, cached, elapsed) = compute_summary_stats(tab);
    let back_label = "[Back to shell (Q/Esc)]";
    let back_w = back_label.chars().count() as u16;

    let cmd_str = tab
        .jobs_file
        .as_ref()
        .map(|j| j.invoking_cmd.as_str())
        .unwrap_or(&tab.entry.invoking_cmd);
    let title_prefix = "haxrun ";
    let max_cmd_w = area
        .width
        .saturating_sub(back_w + title_prefix.len() as u16 + 2) as usize;
    let truncated_cmd = truncate_ellipsis(cmd_str, max_cmd_w);
    let left_len = title_prefix.len() + truncated_cmd.chars().count();
    let pad = area.width.saturating_sub(left_len as u16 + back_w) as usize;

    hitboxes.back_btn = Rect::new(
        area.x + area.width.saturating_sub(back_w),
        area.y,
        back_w,
        1,
    );

    let line1 = Line::from(vec![
        Span::styled(
            title_prefix,
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(truncated_cmd, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(pad)),
        Span::styled(
            back_label,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ]);

    let status_style = match status {
        "Pending" => Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
        "Running" => Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD),
        "Success" => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        "Cancelled" => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        _ => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    };
    let status_text = match status {
        "Running" => format!("{} [RUNNING]", SPINNER[tick % SPINNER.len()]),
        "Pending" => "[PENDING]".to_string(),
        "Success" => "[SUCCESS]".to_string(),
        "Failed" => "[ERROR]".to_string(),
        "Cancelled" => "[CANCELLED]".to_string(),
        _ => status.to_string(),
    };

    let line2 = Line::from(vec![
        Span::styled(status_text, status_style),
        Span::raw(format!(" {}/{} jobs ", ran, total)),
        Span::styled(
            format!("{} success ", succ),
            Style::default().fg(Color::Green),
        ),
        Span::styled(format!("{} error ", err), Style::default().fg(Color::Red)),
        Span::styled(
            format!("{} skipped ", skip),
            Style::default().fg(Color::Yellow),
        ),
        Span::styled(
            format!("{} cached ", cached),
            Style::default().fg(Color::Cyan),
        ),
        Span::raw(format!("{} elapsed time", format_elapsed_ms(elapsed))),
    ]);

    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
}

fn render_jobs_pane(
    frame: &mut Frame,
    area: Rect,
    tab: &mut TabSessionState,
    tick: usize,
    hitboxes: &mut HitBoxes,
) {
    let block = Block::default().borders(Borders::ALL).title("Jobs");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref jf) = tab.jobs_file else {
        return;
    };
    if inner.height < 2 || inner.width < 8 {
        return;
    }

    let visible_rows = (inner.height as usize) / 2;
    if tab.selected_job < tab.job_scroll {
        tab.job_scroll = tab.selected_job;
    } else if visible_rows > 0 && tab.selected_job >= tab.job_scroll + visible_rows {
        tab.job_scroll = tab.selected_job + 1 - visible_rows;
    }

    let now = now_ms();
    let mut lines: Vec<Line> = Vec::new();
    hitboxes.job_rows.clear();

    for (vis_idx, job_idx) in (tab.job_scroll..jf.jobs.len())
        .take(visible_rows)
        .enumerate()
    {
        let job = &jf.jobs[job_idx];
        let is_selected = job_idx == tab.selected_job;
        let row_y = inner.y + (vis_idx * 2) as u16;
        hitboxes
            .job_rows
            .push((Rect::new(inner.x, row_y, inner.width, 2), job_idx));

        let name_part = job.target.as_deref().unwrap_or(&job.cmd_display);
        let head = format!("{}: {}", job.label, name_part);
        let head_trunc = truncate_ellipsis(&head, inner.width as usize);

        let (state_str, state_color) = format_job_state(job, tick);
        let exit_str = match job.exit_code {
            Some(c) => format!("{}", c),
            None => "-".to_string(),
        };
        let elapsed_str = match job.started_at_ms {
            Some(s) => format!(
                "{} elapsed",
                format_elapsed_ms(job.finished_at_ms.unwrap_or(now).saturating_sub(s))
            ),
            None => "-".to_string(),
        };

        let bg = if is_selected {
            Color::Rgb(35, 45, 65)
        } else {
            Color::Reset
        };

        let line1 = Line::from(vec![Span::styled(
            pad_to_width(&head_trunc, inner.width as usize),
            Style::default()
                .fg(if is_selected {
                    Color::White
                } else {
                    Color::Gray
                })
                .bg(bg)
                .add_modifier(if is_selected {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        )]);

        let status_display = truncate_ellipsis(&state_str, inner.width as usize);
        let status_width = status_display.chars().count();
        let detail_width = (inner.width as usize).saturating_sub(status_width);
        let detail = format!("  {}    {}", exit_str, elapsed_str);
        let detail = pad_to_width(&truncate_ellipsis(&detail, detail_width), detail_width);
        let line2 = Line::from(vec![
            Span::styled(
                status_display,
                Style::default()
                    .fg(state_color)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(detail, Style::default().bg(bg)),
        ]);

        lines.push(line1);
        lines.push(line2);
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn format_job_state(job: &JobEntry, tick: usize) -> (String, Color) {
    match job.state {
        JobState::Pending => (
            format!("{} [PENDING]", WAIT_SPINNER[tick % WAIT_SPINNER.len()]),
            Color::DarkGray,
        ),
        JobState::Running => (
            format!("{} [RUNNING]", SPINNER[tick % SPINNER.len()]),
            Color::Blue,
        ),
        JobState::Succeeded => ("[SUCCESS]".to_string(), Color::Green),
        JobState::Failed | JobState::Blocked => ("[ERROR]".to_string(), Color::Red),
        JobState::Cached => ("[CACHED]".to_string(), Color::Cyan),
        JobState::Skipped => ("[SKIPPED]".to_string(), Color::Yellow),
        JobState::Cancelled => ("[CANCELLED]".to_string(), Color::Yellow),
    }
}

fn render_log_pane(
    frame: &mut Frame,
    area: Rect,
    tab: &mut TabSessionState,
    hitboxes: &mut HitBoxes,
    osc8_links: &mut Vec<Osc8LinkRegion>,
) {
    let outer_block = Block::default().borders(Borders::ALL);
    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);
    if inner.height < 5 || inner.width < 16 {
        return;
    }

    // Header bar (2 lines) inside log pane
    let hdr_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(3)])
        .split(inner);

    let bar_area = hdr_chunks[0];
    let log_box_area = hdr_chunks[1];

    // Row 0 of bar_area: Combined (C) | Job (J)    [ Wrap (W) | Follow (F) ]
    let comb_lbl = "Combined (C)";
    let job_lbl = "Job (J)";
    let wrap_lbl = "Wrap (W)";
    let follow_lbl = "Follow (F)";

    let left_len = comb_lbl.len() + 3 + job_lbl.len();
    let right_len = 2 + wrap_lbl.len() + 3 + follow_lbl.len() + 2;
    let gap = (bar_area.width as usize).saturating_sub(left_len + right_len);

    let x0 = bar_area.x;
    let y0 = bar_area.y;
    hitboxes.combined_btn = Rect::new(x0, y0, comb_lbl.len() as u16, 1);
    hitboxes.job_btn = Rect::new(x0 + comb_lbl.len() as u16 + 3, y0, job_lbl.len() as u16, 1);
    let rx = x0 + (left_len + gap) as u16;
    hitboxes.wrap_btn = Rect::new(rx + 2, y0, wrap_lbl.len() as u16, 1);
    hitboxes.follow_btn = Rect::new(
        rx + 2 + wrap_lbl.len() as u16 + 3,
        y0,
        follow_lbl.len() as u16,
        1,
    );

    let comb_style = if tab.log_mode == LogViewMode::Combined {
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        Style::default().fg(Color::Gray)
    };
    let job_style = if tab.log_mode == LogViewMode::Job {
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        Style::default().fg(Color::Gray)
    };
    let wrap_style = if tab.wrap {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red)
    };
    let follow_style = if tab.follow {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Red)
    };

    let bar_line1 = Line::from(vec![
        Span::styled(comb_lbl, comb_style),
        Span::raw(" | "),
        Span::styled(job_lbl, job_style),
        Span::raw(" ".repeat(gap)),
        Span::raw("[ "),
        Span::styled(wrap_lbl, wrap_style),
        Span::raw(" | "),
        Span::styled(follow_lbl, follow_style),
        Span::raw(" ]"),
    ]);

    let (log_path, cmd_str) = tab.active_log_path_and_cmd();
    let abs_log_path = fs::canonicalize(&log_path).unwrap_or_else(|_| log_path.clone());
    let log_str = abs_log_path.to_string_lossy().into_owned();
    let max_half = (bar_area.width as usize).saturating_sub(14) / 2;
    let disp_log = truncate_ellipsis(&log_str, max_half.max(8));
    let disp_cmd = truncate_ellipsis(
        &cmd_str,
        (bar_area.width as usize).saturating_sub(14 + disp_log.chars().count()),
    );

    let log_prefix = "log: ";
    let log_col_start = bar_area.x + log_prefix.len() as u16;
    let log_col_end = log_col_start + disp_log.chars().count() as u16;
    let log_link_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::UNDERLINED);
    osc8_links.push(Osc8LinkRegion {
        row: bar_area.y + 1,
        col_start: log_col_start,
        col_end: log_col_end,
        abs_path: log_str,
        style: log_link_style,
    });

    let bar_line2 = Line::from(vec![
        Span::styled(
            log_prefix,
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(disp_log, log_link_style),
        Span::raw(" | "),
        Span::styled(
            "cmd: ",
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(disp_cmd),
    ]);

    frame.render_widget(Paragraph::new(vec![bar_line1, bar_line2]), bar_area);

    // Inner bordered box for log contents
    let log_block = Block::default().borders(Borders::ALL);
    let log_inner = log_block.inner(log_box_area);
    frame.render_widget(log_block, log_box_area);
    hitboxes.log_inner = log_inner;

    if log_inner.height == 0 || log_inner.width == 0 {
        return;
    }

    let text_height = if tab.wrap {
        log_inner.height as usize
    } else {
        (log_inner.height as usize).saturating_sub(1).max(1)
    };
    let view_width = log_inner.width as usize;

    let raw_lines = read_windowed_log_lines(&log_path, tab.follow, 2000);
    let cwd = tab
        .jobs_file
        .as_ref()
        .map(|j| j.cwd.as_path())
        .unwrap_or(tab.entry.cwd.as_path());

    // Build visual lines and track detected file path spans for OSC 8
    let mut visual_lines: Vec<VisualLineAndLinks> = Vec::new();
    let mut max_line_width: usize = 0;

    for raw_line in &raw_lines {
        let parsed = parse_styled_log_line(raw_line, cwd);
        max_line_width = max_line_width.max(parsed.char_len);

        if tab.wrap {
            let wrapped = wrap_parsed_line(&parsed, view_width);
            visual_lines.extend(wrapped);
        } else {
            let sliced = slice_parsed_line(&parsed, tab.horiz_scroll, view_width);
            visual_lines.push(sliced);
        }
    }

    let total_vis = visual_lines.len();
    let max_scroll = total_vis.saturating_sub(text_height);
    if tab.follow {
        tab.log_scroll_from_top = max_scroll;
    } else if tab.log_scroll_from_top >= max_scroll {
        tab.log_scroll_from_top = max_scroll;
        tab.follow = true;
    }

    let start = tab.log_scroll_from_top.min(max_scroll);
    let end = (start + text_height).min(total_vis);
    let mut render_lines = Vec::with_capacity(end - start);
    for (row_off, (line, links)) in visual_lines[start..end].iter().enumerate() {
        render_lines.push(line.clone());
        let abs_row = log_inner.y + row_off as u16;
        for (c0, c1, uri, st) in links {
            osc8_links.push(Osc8LinkRegion {
                row: abs_row,
                col_start: log_inner.x + *c0,
                col_end: log_inner.x + *c1,
                abs_path: uri.clone(),
                style: *st,
            });
        }
    }

    let text_area = Rect::new(
        log_inner.x,
        log_inner.y,
        log_inner.width,
        text_height as u16,
    );
    frame.render_widget(Paragraph::new(render_lines), text_area);

    // Horizontal scrollbar when Wrap is OFF
    if !tab.wrap && log_inner.height > 1 {
        let max_hs = max_line_width.saturating_sub(view_width);
        let bar_y = log_inner.y + log_inner.height - 1;
        let bar_rect = Rect::new(log_inner.x, bar_y, log_inner.width, 1);
        hitboxes.h_scrollbar = Some((bar_rect, max_hs));

        let bar_w = log_inner.width as usize;
        let thumb_w = horizontal_thumb_width(bar_rect.width, max_hs);
        let thumb_pos = horizontal_thumb_position(tab.horiz_scroll, max_hs, bar_w, thumb_w);
        let mut spans = Vec::with_capacity(3);
        if thumb_pos > 0 {
            spans.push(Span::styled(
                "─".repeat(thumb_pos),
                Style::default().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::styled(
            "█".repeat(thumb_w),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        let after_thumb = bar_w.saturating_sub(thumb_pos + thumb_w);
        if after_thumb > 0 {
            spans.push(Span::styled(
                "─".repeat(after_thumb),
                Style::default().fg(Color::DarkGray),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), bar_rect);
    } else {
        hitboxes.h_scrollbar = None;
    }
}

fn horizontal_thumb_width(bar_width: u16, max_scroll: usize) -> usize {
    if max_scroll == 0 {
        bar_width as usize
    } else {
        (bar_width as usize).min(3)
    }
}

fn horizontal_thumb_position(
    scroll: usize,
    max_scroll: usize,
    bar_width: usize,
    thumb_width: usize,
) -> usize {
    let thumb_travel = bar_width.saturating_sub(thumb_width);
    if max_scroll == 0 || thumb_travel == 0 {
        0
    } else {
        scroll.min(max_scroll) * thumb_travel / max_scroll
    }
}

fn horizontal_scroll_from_thumb(
    thumb_pos: usize,
    max_scroll: usize,
    bar_width: usize,
    thumb_width: usize,
) -> usize {
    let thumb_travel = bar_width.saturating_sub(thumb_width);
    if max_scroll == 0 || thumb_travel == 0 {
        0
    } else {
        thumb_pos.min(thumb_travel) * max_scroll / thumb_travel
    }
}

fn read_windowed_log_lines(path: &Path, tail_only: bool, max_lines: usize) -> Vec<String> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let len = meta.len();
    const TAIL_BYTES: u64 = 512 * 1024;
    const MAX_READ: u64 = 2 * 1024 * 1024;
    let window = if tail_only { TAIL_BYTES } else { MAX_READ };
    let start = len.saturating_sub(window);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }

    let mut bytes = Vec::with_capacity(len.saturating_sub(start) as usize);
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    if start > 0 {
        if let Some(first_newline) = bytes.iter().position(|byte| *byte == b'\n') {
            bytes.drain(..=first_newline);
        } else {
            bytes.clear();
        }
    }

    // Logs can contain arbitrary process output, so decode lossily instead of
    // hiding all later lines after a single non-UTF-8 byte.
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.split_terminator('\n').map(str::to_string).collect();
    if tail_only {
        let skip = lines.len().saturating_sub(max_lines);
        lines.drain(..skip);
    }
    lines
}

struct StyledChar {
    ch: char,
    style: Style,
    link_path: Option<String>,
}

struct ParsedLine {
    chars: Vec<StyledChar>,
    char_len: usize,
}

fn parse_styled_log_line(raw: &str, cwd: &Path) -> ParsedLine {
    // Progress output commonly rewrites one line with carriage returns. Show its
    // final update instead of sending control characters into the text widget.
    let raw = raw.trim_end_matches('\r');
    let raw = raw.rsplit('\r').next().unwrap_or(raw);
    let mut chars = Vec::with_capacity(raw.len());
    let mut cur_style = Style::default();
    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 >= bytes.len() {
                break;
            }
            match bytes[i + 1] {
                b'[' => {
                    // Preserve SGR styling and discard other CSI controls.
                    let mut j = i + 2;
                    while j < bytes.len() && !(0x40..=0x7E).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() {
                        if bytes[j] == b'm' {
                            apply_sgr(&mut cur_style, &raw[i + 2..j]);
                        }
                        i = j + 1;
                        continue;
                    }
                    break;
                }
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    // Skip OSC/DCS strings, including embedded file hyperlinks.
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    // Skip simple ESC controls and their intermediate byte.
                    i += 2;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        if ch.is_control() && ch != '\t' {
            i += ch.len_utf8();
            continue;
        }
        let out_ch = if ch == '\t' { ' ' } else { ch };
        chars.push(StyledChar {
            ch: out_ch,
            style: cur_style,
            link_path: None,
        });
        i += ch.len_utf8();
    }

    // Apply semantic tag highlighting on the plain text representation
    let plain: String = chars.iter().map(|c| c.ch).collect();
    apply_tag_highlights(&plain, &mut chars);
    detect_file_paths(&plain, cwd, &mut chars);

    let char_len = chars.len();
    ParsedLine { chars, char_len }
}

fn apply_sgr(style: &mut Style, codes: &str) {
    if codes.is_empty() || codes == "0" {
        *style = Style::default();
        return;
    }
    for part in codes.split(';') {
        match part {
            "0" | "" => *style = Style::default(),
            "1" => *style = style.add_modifier(Modifier::BOLD),
            "4" => *style = style.add_modifier(Modifier::UNDERLINED),
            "22" => *style = style.remove_modifier(Modifier::BOLD),
            // ANSI black is invisible on many dark terminal backgrounds.
            "30" => *style = style.fg(Color::Gray),
            "31" => *style = style.fg(Color::Red),
            "32" => *style = style.fg(Color::Green),
            "33" => *style = style.fg(Color::Yellow),
            "34" => *style = style.fg(Color::Blue),
            "35" => *style = style.fg(Color::Magenta),
            "36" => *style = style.fg(Color::Cyan),
            "37" => *style = style.fg(Color::White),
            "39" => *style = style.fg(Color::Reset),
            "90" => *style = style.fg(Color::DarkGray),
            "91" => *style = style.fg(Color::LightRed),
            "92" => *style = style.fg(Color::LightGreen),
            "93" => *style = style.fg(Color::LightYellow),
            "94" => *style = style.fg(Color::LightBlue),
            "95" => *style = style.fg(Color::LightMagenta),
            "96" => *style = style.fg(Color::LightCyan),
            "97" => *style = style.fg(Color::White),
            _ => {}
        }
    }
}

fn apply_tag_highlights(plain: &str, chars: &mut [StyledChar]) {
    let tags: &[(&str, Style)] = &[
        (
            "[INFO]",
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        (
            "[HAXRUN]",
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        (
            "[WARN]",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        (
            "[ERROR]",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        (
            "[FAIL]",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        (
            "[SUCCESS]",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    for (tag, st) in tags {
        let mut search_from = 0;
        while let Some(byte_pos) = plain[search_from..].find(tag) {
            let abs_byte = search_from + byte_pos;
            let char_start = plain[..abs_byte].chars().count();
            let char_end = char_start + tag.chars().count();
            for c in &mut chars[char_start..char_end] {
                c.style = *st;
            }
            search_from = abs_byte + tag.len();
        }
    }
    // Highlight leading job prefix [<job>:<iter>] in bold blue if unstyled
    if plain.starts_with('[')
        && let Some(close) = plain.find(']')
    {
        let inside = &plain[1..close];
        if inside.contains(':') && inside.chars().all(|c| c.is_ascii_digit() || c == ':') {
            let char_end = plain[..=close].chars().count();
            for c in &mut chars[..char_end] {
                if c.style.fg.is_none() {
                    c.style = Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD);
                }
            }
        }
    }
}

fn detect_file_paths(plain: &str, cwd: &Path, chars: &mut [StyledChar]) {
    let mut idx = 0;
    while idx < plain.len() {
        // Advance to token start
        let byte_off = idx;
        if plain[byte_off..].starts_with(|c: char| c.is_whitespace()) {
            let ch = plain[byte_off..].chars().next().unwrap();
            idx += ch.len_utf8();
            continue;
        }
        let end = plain[byte_off..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | ')' | ',' | ';'))
            .map(|p| byte_off + p)
            .unwrap_or(plain.len());
        let tok = &plain[byte_off..end];

        // Strip trailing :line or :line:col for filesystem check
        let clean_tok = tok.trim_end_matches(|c: char| c == ':' || c.is_ascii_digit());
        let path_part = if clean_tok.ends_with(':') {
            clean_tok.trim_end_matches(':')
        } else {
            tok
        };

        if path_part.contains('/') && !path_part.contains("://") && path_part.len() >= 2 {
            let cand = if Path::new(path_part).is_absolute() {
                PathBuf::from(path_part)
            } else {
                cwd.join(path_part)
            };
            if cand.exists() {
                let abs = fs::canonicalize(&cand).unwrap_or(cand);
                let abs_s = abs.to_string_lossy().into_owned();
                let c_start = plain[..byte_off].chars().count();
                let c_end = plain[..end].chars().count();
                for c in &mut chars[c_start..c_end] {
                    c.link_path = Some(abs_s.clone());
                    c.style = c.style.add_modifier(Modifier::UNDERLINED);
                }
            }
        }

        idx = if end == byte_off {
            byte_off + plain[byte_off..].chars().next().unwrap().len_utf8()
        } else {
            end
        };
    }
}

fn build_line_and_links(slice: &[StyledChar]) -> (Line<'static>, Vec<(u16, u16, String, Style)>) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut links: Vec<(u16, u16, String, Style)> = Vec::new();
    let mut col: u16 = 0;

    let mut i = 0;
    while i < slice.len() {
        let st = slice[i].style;
        let lp = slice[i].link_path.as_ref();
        let start_col = col;
        let mut s = String::new();
        while i < slice.len() && slice[i].style == st && slice[i].link_path.as_ref() == lp {
            s.push(slice[i].ch);
            col = col.saturating_add(1);
            i += 1;
        }
        if let Some(uri) = lp {
            links.push((start_col, col, uri.clone(), st));
        }
        spans.push(Span::styled(s, st));
    }

    (Line::from(spans), links)
}

type VisualLineAndLinks = (Line<'static>, Vec<(u16, u16, String, Style)>);

fn wrap_parsed_line(parsed: &ParsedLine, width: usize) -> Vec<VisualLineAndLinks> {
    if width == 0 {
        return Vec::new();
    }
    if parsed.chars.is_empty() {
        return vec![(Line::raw(""), Vec::new())];
    }
    let mut out = Vec::new();
    for chunk in parsed.chars.chunks(width) {
        out.push(build_line_and_links(chunk));
    }
    out
}

fn slice_parsed_line(
    parsed: &ParsedLine,
    horiz_scroll: usize,
    width: usize,
) -> (Line<'static>, Vec<(u16, u16, String, Style)>) {
    if horiz_scroll >= parsed.chars.len() {
        return (Line::raw(""), Vec::new());
    }
    let end = (horiz_scroll + width).min(parsed.chars.len());
    build_line_and_links(&parsed.chars[horiz_scroll..end])
}

fn emit_osc8_region(
    out: &mut io::Stdout,
    buf: &ratatui::buffer::Buffer,
    region: &Osc8LinkRegion,
) -> io::Result<()> {
    if region.col_end <= region.col_start || region.row >= buf.area.height {
        return Ok(());
    }
    let col_end = region.col_end.min(buf.area.width);
    if col_end <= region.col_start {
        return Ok(());
    }
    let mut text = String::new();
    for c in region.col_start..col_end {
        text.push_str(buf[(c, region.row)].symbol());
    }
    execute!(out, MoveTo(region.col_start, region.row))?;
    let mut sgr = String::new();
    if let Some(fg) = region.style.fg {
        let code = match fg {
            Color::Cyan => "36",
            Color::Blue => "34",
            Color::Green => "32",
            Color::Red => "31",
            Color::Yellow => "33",
            _ => "39",
        };
        sgr.push_str(&format!("\x1b[4;{}m", code));
    } else {
        sgr.push_str("\x1b[4m");
    }
    write!(
        out,
        "{}\x1b]8;;file://{}\x1b\\{}\x1b]8;;\x1b\\\x1b[0m",
        sgr, region.abs_path, text
    )?;
    Ok(())
}

fn truncate_ellipsis(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn pad_to_width(s: &str, width: usize) -> String {
    let count = s.chars().count();
    if count >= width {
        s.to_string()
    } else {
        let mut out = String::with_capacity(s.len() + (width - count));
        out.push_str(s);
        for _ in 0..(width - count) {
            out.push(' ');
        }
        out
    }
}
