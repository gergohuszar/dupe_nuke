use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, unbounded};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, List, ListItem, Paragraph, Wrap};

use crate::cache::ScanCache;
use crate::config::{AppConfig, ResolvedConfig};
use crate::duplicate::{
    DeleteMode, DeleteReport, DuplicateFile, DuplicateGroup, ScanPhase, ScanProgress, ScanReport,
    apply_deletions, scan_for_duplicates,
};

pub fn run(
    roots: Vec<PathBuf>,
    config: ResolvedConfig,
    cache_path: PathBuf,
    dry_run: bool,
) -> Result<()> {
    let mut terminal = init_terminal()?;
    let result = run_app(&mut terminal, roots, config, cache_path, dry_run);
    restore_terminal(&mut terminal)?;
    result
}

pub fn run_setup_wizard(config_path: PathBuf, defaults: &ResolvedConfig) -> Result<ResolvedConfig> {
    let mut terminal = init_terminal()?;
    let result = run_setup_app(&mut terminal, config_path, defaults);
    restore_terminal(&mut terminal)?;
    result
}

enum Mode {
    Scanning,
    Review(ReviewState),
    Finished(FinishedState),
    Error(String),
}

struct ReviewState {
    report: ScanReport,
    selected_group: usize,
    selected_file: usize,
    status: String,
}

struct FinishedState {
    report: ScanReport,
    delete_report: Option<DeleteReport>,
}

struct App {
    mode: Mode,
    progress: ScanProgress,
    tick: usize,
    should_quit: bool,
    dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupField {
    ScanRoots,
    PreferredBrowser,
    DryRun,
    Save,
}

struct SetupState {
    config_path: PathBuf,
    roots_input: String,
    preferred_input: String,
    dry_run: bool,
    selected_field: SetupField,
    status: String,
    preferred_candidates: Vec<PathBuf>,
    preferred_candidate_index: usize,
}

impl SetupField {
    fn label(self) -> &'static str {
        match self {
            Self::ScanRoots => "Scan paths",
            Self::PreferredBrowser => "Preferred folder browser",
            Self::DryRun => "Dry run",
            Self::Save => "Save",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::ScanRoots => Self::PreferredBrowser,
            Self::PreferredBrowser => Self::DryRun,
            Self::DryRun => Self::Save,
            Self::Save => Self::Save,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::ScanRoots => Self::ScanRoots,
            Self::PreferredBrowser => Self::ScanRoots,
            Self::DryRun => Self::PreferredBrowser,
            Self::Save => Self::DryRun,
        }
    }
}

impl SetupState {
    fn new(config_path: PathBuf, defaults: &ResolvedConfig) -> Self {
        let roots_input = join_paths(defaults.scan_roots());
        let preferred_input = join_paths(defaults.preferred_folders());
        let status = format!(
            "Add at least one scan path, then save. Config will be written to {}.",
            config_path.display()
        );

        Self {
            config_path,
            roots_input,
            preferred_input,
            dry_run: defaults.dry_run(),
            selected_field: SetupField::ScanRoots,
            status,
            preferred_candidates: Vec::new(),
            preferred_candidate_index: 0,
        }
    }

    fn selected_input_mut(&mut self) -> Option<&mut String> {
        match self.selected_field {
            SetupField::ScanRoots => Some(&mut self.roots_input),
            SetupField::PreferredBrowser | SetupField::DryRun | SetupField::Save => None,
        }
    }

    fn move_next(&mut self) {
        self.selected_field = self.selected_field.next();
        self.refresh_preferred_candidates_if_needed();
    }

    fn move_previous(&mut self) {
        self.selected_field = self.selected_field.previous();
        self.refresh_preferred_candidates_if_needed();
    }

    fn toggle_dry_run(&mut self) {
        self.dry_run = !self.dry_run;
        self.status = if self.dry_run {
            "Dry run enabled. The review screen will simulate deletions until you disable it."
                .to_string()
        } else {
            "Dry run disabled. Applying changes will remove non-kept duplicates.".to_string()
        };
    }

    fn refresh_preferred_candidates_if_needed(&mut self) {
        if matches!(self.selected_field, SetupField::PreferredBrowser) {
            self.refresh_preferred_candidates();
        }
    }

    fn refresh_preferred_candidates(&mut self) {
        match discover_preferred_candidates(
            self.config_path.parent().unwrap_or_else(|| Path::new(".")),
            &self.roots_input,
        ) {
            Ok(candidates) => {
                self.preferred_candidates = candidates;
                if self.preferred_candidates.is_empty() {
                    self.preferred_candidate_index = 0;
                    self.status =
                        "No folders found under the current scan paths. Add a valid scan path first."
                            .to_string();
                } else {
                    self.preferred_candidate_index = self
                        .preferred_candidate_index
                        .min(self.preferred_candidates.len().saturating_sub(1));
                    self.status = format!(
                        "{} folder(s) available for preferred selection.",
                        self.preferred_candidates.len()
                    );
                }
            }
            Err(error) => {
                self.preferred_candidates.clear();
                self.preferred_candidate_index = 0;
                self.status = error.to_string();
            }
        }
    }

    fn move_candidate_up(&mut self) {
        if self.selected_field == SetupField::PreferredBrowser {
            if self.preferred_candidate_index > 0 {
                self.preferred_candidate_index -= 1;
            } else {
                self.move_previous();
            }
        }
    }

    fn move_candidate_down(&mut self) {
        if self.selected_field == SetupField::PreferredBrowser {
            if self.preferred_candidate_index + 1 < self.preferred_candidates.len() {
                self.preferred_candidate_index += 1;
            } else {
                self.move_next();
            }
        }
    }

    fn toggle_current_preferred_candidate(&mut self) {
        let Some(candidate) = self
            .preferred_candidates
            .get(self.preferred_candidate_index)
            .cloned()
        else {
            self.status = "No preferred-folder candidate is selected.".to_string();
            return;
        };

        let mut selected = parse_path_list_input(&self.preferred_input)
            .into_iter()
            .collect::<BTreeSet<_>>();
        if !selected.insert(candidate.clone()) {
            selected.remove(&candidate);
        }

        self.preferred_input = join_paths(&selected.into_iter().collect::<Vec<_>>());
        self.status = format!("Updated preferred folders with {}.", candidate.display());
    }

    fn current_preferred_selections(&self) -> BTreeSet<PathBuf> {
        parse_path_list_input(&self.preferred_input)
            .into_iter()
            .collect()
    }

    fn save(&mut self) -> Result<ResolvedConfig> {
        let app_config = AppConfig {
            scan_roots: parse_path_list_input(&self.roots_input),
            preferred_folders: parse_path_list_input(&self.preferred_input),
            dry_run: self.dry_run,
        };
        if app_config.scan_roots.is_empty() {
            return Err(anyhow!("at least one scan path is required"));
        }

        let base_dir = self.config_path.parent().unwrap_or_else(|| Path::new("."));
        let resolved = app_config.resolve(base_dir)?;
        app_config.save_to_path(&self.config_path)?;
        Ok(resolved)
    }
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    roots: Vec<PathBuf>,
    config: ResolvedConfig,
    cache_path: PathBuf,
    dry_run: bool,
) -> Result<()> {
    let (progress_tx, progress_rx) = unbounded();
    let (result_tx, result_rx) = unbounded();
    let cache = Arc::new(Mutex::new(ScanCache::load(cache_path)?));
    std::thread::spawn(move || {
        let result = scan_for_duplicates(&roots, &config, &progress_tx, Some(&cache));
        if let Ok(cache) = cache.lock() {
            let _ = cache.save();
        }
        let _ = result_tx.send(result);
    });

    let mut app = App {
        mode: Mode::Scanning,
        progress: ScanProgress {
            phase: ScanPhase::Discovering,
            discovered_images: 0,
            hashed_files: 0,
            hash_total: 0,
            verified_groups: 0,
            verify_total: 0,
            message: "Starting scan".to_string(),
        },
        tick: 0,
        should_quit: false,
        dry_run,
    };

    while !app.should_quit {
        drain_scan_progress(&mut app, &progress_rx);
        drain_scan_result(&mut app, &result_rx);

        terminal.draw(|frame| match &app.mode {
            Mode::Scanning => draw_scanning(frame, &app.progress, app.tick),
            Mode::Review(review) => draw_review(frame, review),
            Mode::Finished(finished) => draw_finished(frame, finished),
            Mode::Error(message) => draw_error(frame, message),
        })?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && accepts_key_event(key.kind)
        {
            handle_key_event(&mut app, key.code)?;
        }

        app.tick = app.tick.wrapping_add(1);
    }

    Ok(())
}

fn run_setup_app(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    config_path: PathBuf,
    defaults: &ResolvedConfig,
) -> Result<ResolvedConfig> {
    let mut setup = SetupState::new(config_path, defaults);

    loop {
        terminal.draw(|frame| draw_setup(frame, &setup))?;

        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if accepts_key_event(key.kind) => {
                    match handle_setup_key_event(&mut setup, key.code) {
                        SetupAction::None => {}
                        SetupAction::Cancel => return Err(anyhow!("setup cancelled")),
                        SetupAction::Save => match setup.save() {
                            Ok(config) => return Ok(config),
                            Err(error) => setup.status = error.to_string(),
                        },
                    }
                }
                Event::Paste(text) => {
                    if let Some(input) = setup.selected_input_mut() {
                        input.push_str(&text);
                    }
                }
                _ => {}
            }
        }
    }
}

enum SetupAction {
    None,
    Save,
    Cancel,
}

fn handle_setup_key_event(setup: &mut SetupState, key: KeyCode) -> SetupAction {
    match key {
        KeyCode::Esc => SetupAction::Cancel,
        KeyCode::Left if setup.selected_field != SetupField::DryRun => {
            setup.move_previous();
            SetupAction::None
        }
        KeyCode::Right if setup.selected_field != SetupField::DryRun => {
            setup.move_next();
            SetupAction::None
        }
        KeyCode::BackTab => {
            setup.move_previous();
            SetupAction::None
        }
        KeyCode::Tab => {
            setup.move_next();
            SetupAction::None
        }
        KeyCode::Up => {
            if setup.selected_field == SetupField::PreferredBrowser {
                setup.move_candidate_up();
            } else {
                setup.move_previous();
            }
            SetupAction::None
        }
        KeyCode::Down => {
            if setup.selected_field == SetupField::PreferredBrowser {
                setup.move_candidate_down();
            } else {
                setup.move_next();
            }
            SetupAction::None
        }
        KeyCode::Left => {
            if setup.selected_field == SetupField::DryRun {
                setup.toggle_dry_run();
            }
            SetupAction::None
        }
        KeyCode::Right => {
            if setup.selected_field == SetupField::DryRun {
                setup.toggle_dry_run();
            }
            SetupAction::None
        }
        KeyCode::Enter => match setup.selected_field {
            SetupField::DryRun => {
                setup.toggle_dry_run();
                SetupAction::None
            }
            SetupField::PreferredBrowser => {
                setup.toggle_current_preferred_candidate();
                SetupAction::None
            }
            SetupField::Save => SetupAction::Save,
            SetupField::ScanRoots => {
                setup.move_next();
                SetupAction::None
            }
        },
        KeyCode::Delete => {
            if let Some(input) = setup.selected_input_mut() {
                input.clear();
            }
            SetupAction::None
        }
        KeyCode::Backspace => {
            if let Some(input) = setup.selected_input_mut() {
                input.pop();
            }
            SetupAction::None
        }
        KeyCode::Char(' ') => {
            if setup.selected_field == SetupField::DryRun {
                setup.toggle_dry_run();
            } else if setup.selected_field == SetupField::PreferredBrowser {
                setup.toggle_current_preferred_candidate();
            } else if let Some(input) = setup.selected_input_mut() {
                input.push(' ');
            }
            SetupAction::None
        }
        KeyCode::Char('r') if setup.selected_field == SetupField::PreferredBrowser => {
            setup.refresh_preferred_candidates();
            SetupAction::None
        }
        KeyCode::Char(c) => {
            if let Some(input) = setup.selected_input_mut() {
                input.push(c);
                if setup.selected_field == SetupField::ScanRoots {
                    setup.status =
                        "Scan paths updated. Press Tab to browse folders for preferred selection."
                            .to_string();
                }
            }
            SetupAction::None
        }
        _ => SetupAction::None,
    }
}

fn drain_scan_progress(app: &mut App, rx: &Receiver<ScanProgress>) {
    while let Ok(progress) = rx.try_recv() {
        app.progress = progress;
    }
}

fn drain_scan_result(app: &mut App, rx: &Receiver<Result<ScanReport>>) {
    while let Ok(result) = rx.try_recv() {
        match result {
            Ok(report) => {
                app.progress.phase = ScanPhase::Finished;
                if report.groups.is_empty() {
                    app.mode = Mode::Finished(FinishedState {
                        report,
                        delete_report: None,
                    });
                } else {
                    let status = if report.unresolved_groups() > 0 {
                        format!(
                            "{} group(s) still require an explicit keep choice",
                            report.unresolved_groups()
                        )
                    } else if app.dry_run {
                        "Review the keep target for each group, then press a to simulate deletion"
                            .to_string()
                    } else {
                        "Review the keep target for each group, then press a to delete the rest"
                            .to_string()
                    };

                    app.mode = Mode::Review(ReviewState {
                        report,
                        selected_group: 0,
                        selected_file: 0,
                        status,
                    });
                }
            }
            Err(error) => {
                app.mode = Mode::Error(error.to_string());
            }
        }
    }
}

fn handle_key_event(app: &mut App, key: KeyCode) -> Result<()> {
    match &mut app.mode {
        Mode::Scanning => match key {
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            _ => {}
        },
        Mode::Review(review) => match key {
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            KeyCode::Up | KeyCode::Char('k') => review.select_previous_group(app.dry_run),
            KeyCode::Down | KeyCode::Char('j') => review.select_next_group(app.dry_run),
            KeyCode::Left | KeyCode::Char('h') => review.select_previous_file(app.dry_run),
            KeyCode::Right | KeyCode::Char('l') => review.select_next_file(app.dry_run),
            KeyCode::Enter | KeyCode::Char(' ') => review.confirm_selection(app.dry_run),
            KeyCode::Char('n') => review.select_next_unresolved(app.dry_run),
            KeyCode::Char('a') => {
                if review.report.unresolved_groups() > 0 {
                    review.status = format!(
                        "{} group(s) still require a keep choice before deletion",
                        review.report.unresolved_groups()
                    );
                } else {
                    let mode = if app.dry_run {
                        DeleteMode::DryRun
                    } else {
                        DeleteMode::Delete
                    };
                    let delete_report = apply_deletions(&review.report.groups, mode)?;
                    app.mode = Mode::Finished(FinishedState {
                        report: review.report.clone(),
                        delete_report: Some(delete_report),
                    });
                }
            }
            _ => {}
        },
        Mode::Finished(_) => match key {
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => app.should_quit = true,
            _ => {}
        },
        Mode::Error(_) => match key {
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => app.should_quit = true,
            _ => {}
        },
    }

    Ok(())
}

impl ReviewState {
    fn current_group(&self) -> &DuplicateGroup {
        &self.report.groups[self.selected_group]
    }

    fn current_group_mut(&mut self) -> &mut DuplicateGroup {
        &mut self.report.groups[self.selected_group]
    }

    fn select_previous_group(&mut self, dry_run: bool) {
        if self.selected_group > 0 {
            self.selected_group -= 1;
            self.selected_file = 0;
            self.refresh_status(dry_run);
        }
    }

    fn select_next_group(&mut self, dry_run: bool) {
        if self.selected_group + 1 < self.report.groups.len() {
            self.selected_group += 1;
            self.selected_file = 0;
            self.refresh_status(dry_run);
        }
    }

    fn select_previous_file(&mut self, dry_run: bool) {
        if self.selected_file > 0 {
            self.selected_file -= 1;
            self.refresh_status(dry_run);
        }
    }

    fn select_next_file(&mut self, dry_run: bool) {
        if self.selected_file + 1 < self.current_group().files.len() {
            self.selected_file += 1;
            self.refresh_status(dry_run);
        }
    }

    fn select_next_unresolved(&mut self, dry_run: bool) {
        if let Some(index) = self
            .report
            .groups
            .iter()
            .enumerate()
            .find(|(index, group)| *index > self.selected_group && group.unresolved())
            .map(|(index, _)| index)
            .or_else(|| {
                self.report
                    .groups
                    .iter()
                    .enumerate()
                    .find(|(_, group)| group.unresolved())
                    .map(|(index, _)| index)
            })
        {
            self.selected_group = index;
            self.selected_file = 0;
            self.refresh_status(dry_run);
        }
    }

    fn confirm_selection(&mut self, dry_run: bool) {
        let selected_file = self.selected_file;
        self.current_group_mut().set_keep_index(selected_file);
        self.refresh_status(dry_run);
    }

    fn refresh_status(&mut self, dry_run: bool) {
        let unresolved = self.report.unresolved_groups();
        let current_group = self.current_group();
        self.status = if current_group.unresolved() {
            "Multiple preferred-folder copies exist in this group. Choose the file to keep."
                .to_string()
        } else if unresolved > 0 {
            format!("{unresolved} group(s) still require a keep choice")
        } else if dry_run {
            "All groups are resolved. Press a to simulate deletion without removing files."
                .to_string()
        } else {
            "All groups are resolved. Press a to delete the selected duplicates.".to_string()
        };
    }
}

fn init_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    Terminal::new(CrosstermBackend::new(stdout)).map_err(Into::into)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn draw_setup(frame: &mut ratatui::Frame<'_>, setup: &SetupState) {
    let area = frame.area();
    let instructions_height = if area.height < 24 { 5 } else { 7 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(instructions_height),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(area);

    let title = Paragraph::new("Initial setup").block(
        Block::default()
            .borders(Borders::ALL)
            .title("Configuration Wizard"),
    );
    frame.render_widget(title, chunks[0]);

    let instructions = Paragraph::new(vec![
        Line::from("No effective scan path is configured yet."),
        Line::from("Enter one or more paths separated by ';'."),
        Line::from("Tab, Enter, Left, Right, Up, Down: move between fields"),
        Line::from("Space/Enter on folder list: toggle preferred folder."),
        Line::from("r: refresh from scan paths  Esc: cancel setup"),
    ])
    .wrap(Wrap { trim: true })
    .block(Block::default().borders(Borders::ALL).title("How to use"));
    frame.render_widget(instructions, chunks[1]);

    let body = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(5),
            Constraint::Length(3),
            Constraint::Length(3),
        ])
        .split(chunks[2]);

    let roots_selected = setup.selected_field == SetupField::ScanRoots;
    let roots_width = body[0].width.saturating_sub(2) as usize;
    frame.render_widget(
        Paragraph::new(make_setup_field_lines(
            &setup.roots_input,
            roots_selected,
            roots_width,
        ))
        .wrap(Wrap { trim: false })
        .style(if roots_selected {
            active_fill_style()
        } else {
            Style::default()
        })
        .block(setup_block("Scan paths", roots_selected)),
        body[0],
    );

    let selected_preferred = setup.current_preferred_selections();
    let browser_capacity = body[1].height.saturating_sub(2) as usize;
    let (browser_start, browser_end) = visible_window(
        setup.preferred_candidate_index,
        setup.preferred_candidates.len(),
        browser_capacity,
    );
    let browser_items = if setup.preferred_candidates.is_empty() {
        vec![ListItem::new(
            "No folders available. Add scan paths, then press r here.",
        )]
    } else {
        setup
            .preferred_candidates
            .iter()
            .enumerate()
            .skip(browser_start)
            .take(browser_end.saturating_sub(browser_start))
            .map(|(index, path)| {
                let marked = selected_preferred.contains(path);
                let selected = setup.selected_field == SetupField::PreferredBrowser
                    && index == setup.preferred_candidate_index;
                let style = if selected {
                    active_fill_style()
                } else if marked {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default()
                };
                ListItem::new(format!(
                    "{} {}",
                    if marked { "[x]" } else { "[ ]" },
                    path.display()
                ))
                .style(style)
            })
            .collect::<Vec<_>>()
    };
    frame.render_widget(
        List::new(browser_items).block(setup_block(
            "Preferred folder browser",
            setup.selected_field == SetupField::PreferredBrowser,
        )),
        body[1],
    );

    let dry_run_style = if setup.selected_field == SetupField::DryRun {
        active_fill_style()
    } else {
        Style::default()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(
                "{} {}",
                if setup.dry_run { "[x]" } else { "[ ]" },
                "Dry run"
            ),
            dry_run_style,
        )))
        .block(setup_block(
            "Mode",
            setup.selected_field == SetupField::DryRun,
        )),
        body[2],
    );

    let save_style = if setup.selected_field == SetupField::Save {
        active_fill_style()
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "Save config and start scan",
            save_style,
        )))
        .block(setup_block(
            "Action",
            setup.selected_field == SetupField::Save,
        )),
        body[3],
    );

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(setup.status.clone()),
            Line::from(format!(
                "{} | Browser: {} / {}",
                setup.selected_field.label(),
                if setup.preferred_candidates.is_empty() {
                    0
                } else {
                    setup.preferred_candidate_index + 1
                },
                setup.preferred_candidates.len()
            )),
        ])
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Status")),
        chunks[3],
    );

    if roots_selected {
        let visible_roots = visible_input_tail(&setup.roots_input, roots_width);
        let cursor_x = body[0].x
            + 1
            + visible_char_width(&visible_roots).min(body[0].width.saturating_sub(3) as usize)
                as u16;
        let cursor_y = body[0].y + 1;
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn draw_scanning(frame: &mut ratatui::Frame<'_>, progress: &ScanProgress, tick: usize) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(8),
            Constraint::Min(3),
        ])
        .split(area);

    let title = Paragraph::new("Exact image duplicate scan")
        .block(Block::default().borders(Borders::ALL).title("Status"));
    frame.render_widget(title, chunks[0]);

    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title("Progress"))
        .gauge_style(Style::default().fg(Color::Cyan))
        .ratio(animated_ratio(progress, tick))
        .label(progress.message.clone());
    frame.render_widget(gauge, chunks[1]);

    let stats = vec![
        Line::from(format!("Phase: {}", phase_label(&progress.phase))),
        Line::from(format!(
            "Image files discovered: {}",
            progress.discovered_images
        )),
        Line::from(format!(
            "{}: {} / {}",
            phase_progress_label(&progress.phase),
            progress.hashed_files,
            progress.hash_total
        )),
        Line::from(format!(
            "Verified duplicate groups: {} / {}",
            progress.verified_groups, progress.verify_total
        )),
        Line::from("Press q to quit without deleting anything."),
    ];
    let paragraph = Paragraph::new(stats)
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Details"));
    frame.render_widget(paragraph, chunks[2]);
}

fn draw_review(frame: &mut ratatui::Frame<'_>, review: &ReviewState) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(10),
            Constraint::Length(4),
        ])
        .split(area);

    let summary = Paragraph::new(vec![
        Line::from(format!(
            "{} duplicate groups | {} removable files | {} reclaimable",
            review.report.duplicate_groups,
            review.report.duplicate_files,
            format_bytes(review.report.reclaimable_bytes)
        )),
        Line::from(format!(
            "{} images scanned | {} files hashed",
            review.report.scanned_images, review.report.hashed_candidates
        )),
    ])
    .block(Block::default().borders(Borders::ALL).title("Scan Summary"));
    frame.render_widget(summary, chunks[0]);

    let content = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(chunks[1]);

    let group_capacity = content[0].height.saturating_sub(2) as usize;
    let (group_start, group_end) = visible_window(
        review.selected_group,
        review.report.groups.len(),
        group_capacity,
    );
    let group_items = review
        .report
        .groups
        .iter()
        .enumerate()
        .skip(group_start)
        .take(group_end.saturating_sub(group_start))
        .map(|(index, group)| {
            let prefix = if index == review.selected_group {
                "> "
            } else {
                "  "
            };
            let marker = if group.unresolved() { "!" } else { " " };
            let text = format!(
                "{prefix}[{marker}] Group {} | {} files | {}",
                index + 1,
                group.files.len(),
                format_bytes(group.reclaimable_bytes())
            );
            let style = if index == review.selected_group {
                Style::default().bg(Color::DarkGray).fg(Color::White)
            } else if group.unresolved() {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            };
            ListItem::new(text).style(style)
        })
        .collect::<Vec<_>>();
    let groups =
        List::new(group_items).block(Block::default().borders(Borders::ALL).title(format!(
            "Duplicate Groups ({}/{})",
            review.selected_group + 1,
            review.report.groups.len()
        )));
    frame.render_widget(groups, content[0]);

    let current_group = review.current_group();
    let file_capacity = content[1].height.saturating_sub(2) as usize;
    let (file_start, file_end) = visible_window(
        review.selected_file,
        current_group.files.len(),
        file_capacity,
    );
    let file_items = current_group
        .files
        .iter()
        .enumerate()
        .skip(file_start)
        .take(file_end.saturating_sub(file_start))
        .map(|(index, file)| make_file_item(index, file, current_group, review.selected_file))
        .collect::<Vec<_>>();
    let files = List::new(file_items).block(Block::default().borders(Borders::ALL).title(format!(
        "Files ({}/{})",
        review.selected_file + 1,
        current_group.files.len()
    )));
    frame.render_widget(files, content[1]);

    let footer = Paragraph::new(vec![
        Line::from(review.status.clone()),
        Line::from(
            "Up/Down: groups  Left/Right: files  Enter: keep selected  n: next unresolved  a: apply action  q: quit",
        ),
    ])
    .wrap(Wrap { trim: true })
    .block(Block::default().borders(Borders::ALL).title("Review"));
    frame.render_widget(footer, chunks[2]);
}

fn draw_finished(frame: &mut ratatui::Frame<'_>, finished: &FinishedState) {
    let area = centered_rect(80, 50, frame.area());
    let mut lines = vec![
        Line::from(format!(
            "Duplicate groups: {}",
            finished.report.duplicate_groups
        )),
        Line::from(format!(
            "Removable files: {}",
            finished.report.duplicate_files
        )),
        Line::from(format!(
            "Potential savings: {}",
            format_bytes(finished.report.reclaimable_bytes)
        )),
    ];

    match &finished.delete_report {
        Some(report) => {
            lines.push(Line::from(""));
            if report.dry_run {
                lines.push(Line::from(format!(
                    "Would delete files: {}",
                    report.deleted_files
                )));
                lines.push(Line::from(format!(
                    "Would free space: {}",
                    format_bytes(report.reclaimed_bytes)
                )));
                lines.push(Line::from(
                    "Dry run mode was enabled. No files were removed.",
                ));
            } else {
                lines.push(Line::from(format!(
                    "Deleted files: {}",
                    report.deleted_files
                )));
                lines.push(Line::from(format!(
                    "Freed space: {}",
                    format_bytes(report.reclaimed_bytes)
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::from("Press Enter, Esc, or q to exit."));
        }
        None => {
            lines.push(Line::from(""));
            lines.push(Line::from("No duplicates were deleted."));
            lines.push(Line::from("Press Enter, Esc, or q to exit."));
        }
    }

    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Summary"));
    frame.render_widget(paragraph, area);
}

fn draw_error(frame: &mut ratatui::Frame<'_>, message: &str) {
    let area = centered_rect(80, 40, frame.area());
    let paragraph = Paragraph::new(vec![
        Line::from(Span::styled(
            "The scan failed.",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(message.to_string()),
        Line::from(""),
        Line::from("Press Enter, Esc, or q to exit."),
    ])
    .wrap(Wrap { trim: true })
    .block(Block::default().borders(Borders::ALL).title("Error"));
    frame.render_widget(paragraph, area);
}

fn make_file_item(
    index: usize,
    file: &DuplicateFile,
    group: &DuplicateGroup,
    selected_file: usize,
) -> ListItem<'static> {
    let selected = index == selected_file;
    let keep = index == group.keep_index;
    let prefix = if selected { "> " } else { "  " };
    let action = if keep { "KEEP" } else { "DROP" };
    let preferred = if file.preferred { " preferred" } else { "" };
    let text = format!(
        "{prefix}{action:<4} | {} | {}{}",
        format_bytes(file.size),
        file.path.display(),
        preferred
    );
    let style = if selected {
        Style::default().bg(Color::DarkGray).fg(Color::White)
    } else if keep {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else if file.preferred {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    };
    ListItem::new(text).style(style)
}

fn animated_ratio(progress: &ScanProgress, tick: usize) -> f64 {
    match progress.phase {
        ScanPhase::Discovering => {
            let pulse = ((tick % 24) as f64) / 120.0;
            (progress.ratio().max(0.06) + pulse).clamp(0.06, 0.24)
        }
        _ => progress.ratio(),
    }
}

fn phase_label(phase: &ScanPhase) -> &'static str {
    match phase {
        ScanPhase::Discovering => "Discovering files",
        ScanPhase::Fingerprinting => "Fingerprinting size matches",
        ScanPhase::Hashing => "Hashing exact candidates",
        ScanPhase::Verifying => "Verifying byte-for-byte matches",
        ScanPhase::Finished => "Finished",
    }
}

fn phase_progress_label(phase: &ScanPhase) -> &'static str {
    match phase {
        ScanPhase::Discovering => "Current work",
        ScanPhase::Fingerprinting => "Fingerprinted candidates",
        ScanPhase::Hashing => "Hashed candidates",
        ScanPhase::Verifying => "Current work",
        ScanPhase::Finished => "Hashed candidates",
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn accepts_key_event(kind: KeyEventKind) -> bool {
    matches!(kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

fn setup_block(title: &'static str, selected: bool) -> Block<'static> {
    let block = Block::default().borders(Borders::ALL).title(if selected {
        Span::styled(
            title,
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::raw(title)
    });
    if selected {
        block.border_style(Style::default().fg(Color::Green))
    } else {
        block
    }
}

fn active_fill_style() -> Style {
    Style::default()
        .bg(Color::Green)
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD)
}

fn make_setup_field_lines(value: &str, selected: bool, width: usize) -> Vec<Line<'static>> {
    let display = if selected {
        let visible = visible_input_tail(value, width);
        if visible.is_empty() {
            " ".to_string()
        } else {
            visible
        }
    } else if value.trim().is_empty() {
        "<empty>".to_string()
    } else {
        visible_input_tail(value, width)
    };

    vec![Line::from(Span::styled(
        display,
        if selected {
            active_fill_style()
        } else {
            Style::default()
        },
    ))]
}

fn visible_char_width(value: &str) -> usize {
    value.chars().count()
}

fn visible_input_tail(value: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }

    let chars = value.chars().collect::<Vec<_>>();
    if chars.len() <= width {
        return value.to_string();
    }

    if width == 1 {
        return "…".to_string();
    }

    let tail = chars[chars.len().saturating_sub(width - 1)..]
        .iter()
        .collect::<String>();
    format!("…{tail}")
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_path_list_input(input: &str) -> Vec<PathBuf> {
    input
        .split([';', '\n', '\r'])
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn discover_preferred_candidates(base_dir: &Path, roots_input: &str) -> Result<Vec<PathBuf>> {
    let roots = parse_path_list_input(roots_input);
    if roots.is_empty() {
        return Ok(Vec::new());
    }

    let mut candidates = BTreeSet::new();
    for root in roots {
        let candidate = if root.is_absolute() {
            root
        } else {
            base_dir.join(root)
        };
        let canonical_root = fs::canonicalize(&candidate)
            .with_context(|| format!("failed to open scan path {}", candidate.display()))?;
        if !canonical_root.is_dir() {
            continue;
        }

        let mut stack = vec![canonical_root];
        while let Some(dir) = stack.pop() {
            if candidates.insert(dir.clone()) {
                for entry in fs::read_dir(&dir)
                    .with_context(|| format!("failed to read directory {}", dir.display()))?
                {
                    let entry = entry?;
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    }
                }
            }
        }
    }

    Ok(candidates.into_iter().collect())
}

fn visible_window(selected: usize, total: usize, capacity: usize) -> (usize, usize) {
    if total == 0 || capacity == 0 {
        return (0, total);
    }

    let half = capacity / 2;
    let mut start = selected.saturating_sub(half);
    let end = (start + capacity).min(total);
    if end - start < capacity {
        start = end.saturating_sub(capacity);
    }
    (start, end)
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn review_confirm_marks_group_resolved() {
        let mut review = ReviewState {
            report: ScanReport {
                scanned_images: 2,
                hashed_candidates: 2,
                duplicate_groups: 1,
                duplicate_files: 1,
                reclaimable_bytes: 12,
                groups: vec![DuplicateGroup {
                    files: vec![
                        DuplicateFile {
                            path: Path::new("a.jpg").to_path_buf(),
                            size: 12,
                            preferred: true,
                        },
                        DuplicateFile {
                            path: Path::new("b.jpg").to_path_buf(),
                            size: 12,
                            preferred: true,
                        },
                    ],
                    keep_index: 0,
                    needs_user_choice: true,
                    user_confirmed: false,
                }],
            },
            selected_group: 0,
            selected_file: 1,
            status: String::new(),
        };

        review.confirm_selection(false);

        assert_eq!(review.report.groups[0].keep_index, 1);
        assert!(review.report.groups[0].user_confirmed);
        assert_eq!(review.report.unresolved_groups(), 0);
    }

    #[test]
    fn dry_run_status_mentions_simulation() {
        let mut review = ReviewState {
            report: ScanReport {
                scanned_images: 2,
                hashed_candidates: 2,
                duplicate_groups: 1,
                duplicate_files: 1,
                reclaimable_bytes: 12,
                groups: vec![DuplicateGroup {
                    files: vec![
                        DuplicateFile {
                            path: Path::new("a.jpg").to_path_buf(),
                            size: 12,
                            preferred: false,
                        },
                        DuplicateFile {
                            path: Path::new("b.jpg").to_path_buf(),
                            size: 12,
                            preferred: false,
                        },
                    ],
                    keep_index: 0,
                    needs_user_choice: false,
                    user_confirmed: true,
                }],
            },
            selected_group: 0,
            selected_file: 0,
            status: String::new(),
        };

        review.refresh_status(true);

        assert!(review.status.contains("simulate deletion"));
    }

    #[test]
    fn parse_path_list_supports_semicolon_and_newline_separators() {
        let paths = parse_path_list_input("C:\\Photos; D:\\Archive\nrelative\\scan");

        assert_eq!(
            paths,
            vec![
                PathBuf::from(r"C:\Photos"),
                PathBuf::from(r"D:\Archive"),
                PathBuf::from(r"relative\scan"),
            ]
        );
    }

    #[test]
    fn setup_allows_k_and_q_characters_in_text_fields() {
        let mut setup = SetupState::new(
            PathBuf::from("duplicate-remover.toml"),
            &ResolvedConfig::default(),
        );

        handle_setup_key_event(&mut setup, KeyCode::Char('k'));
        handle_setup_key_event(&mut setup, KeyCode::Char('q'));

        assert_eq!(setup.roots_input, "kq");
    }

    #[test]
    fn discover_preferred_candidates_includes_roots_and_subfolders() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("scan");
        let nested = root.join("nested");
        let child = nested.join("child");
        fs::create_dir_all(&child).unwrap();

        let candidates = discover_preferred_candidates(temp.path(), "scan").unwrap();

        assert!(candidates.contains(&fs::canonicalize(&root).unwrap()));
        assert!(candidates.contains(&fs::canonicalize(&nested).unwrap()));
        assert!(candidates.contains(&fs::canonicalize(&child).unwrap()));
    }

    #[test]
    fn toggling_preferred_browser_updates_input() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("scan");
        let keep = root.join("keep");
        fs::create_dir_all(&keep).unwrap();

        let mut setup = SetupState::new(
            temp.path().join("duplicate-remover.toml"),
            &ResolvedConfig::default(),
        );
        setup.roots_input = "scan".to_string();
        setup.selected_field = SetupField::PreferredBrowser;
        setup.refresh_preferred_candidates();

        let keep_path = fs::canonicalize(&keep).unwrap();
        setup.preferred_candidate_index = setup
            .preferred_candidates
            .iter()
            .position(|path| path == &keep_path)
            .unwrap();
        setup.toggle_current_preferred_candidate();

        assert!(parse_path_list_input(&setup.preferred_input).contains(&keep_path));
    }

    #[test]
    fn preferred_browser_up_at_top_moves_to_previous_field() {
        let mut setup = SetupState::new(
            PathBuf::from("duplicate-remover.toml"),
            &ResolvedConfig::default(),
        );
        setup.selected_field = SetupField::PreferredBrowser;
        setup.preferred_candidates = vec![PathBuf::from("scan"), PathBuf::from("scan\\keep")];
        setup.preferred_candidate_index = 0;

        handle_setup_key_event(&mut setup, KeyCode::Up);

        assert_eq!(setup.selected_field, SetupField::ScanRoots);
    }
}
