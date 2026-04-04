use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, unbounded};
use ratatui::Terminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::prelude::CrosstermBackend;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Gauge, List, ListItem, ListState, Paragraph, Wrap};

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
    install_panic_hook();
    let result = run_app(&mut terminal, roots, config, cache_path, dry_run);
    restore_terminal(&mut terminal)?;
    result
}

pub fn run_setup_wizard(
    config_path: PathBuf,
    defaults: &ResolvedConfig,
    missing_keys: &[&str],
) -> Result<ResolvedConfig> {
    let mut terminal = init_terminal()?;
    install_panic_hook();
    let result = run_setup_app(&mut terminal, config_path, defaults, missing_keys);
    restore_terminal(&mut terminal)?;
    result
}

fn install_panic_hook() {
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original_hook(info);
    }));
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
    group_list_state: ListState,
    file_list_state: ListState,
    status: String,
    confirm: Option<ConfirmAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmAction {
    Quit,
    Apply { dry_run: bool },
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
    ByteByByte,
    Save,
}

struct SetupState {
    config_path: PathBuf,
    roots_input: String,
    preferred_input: String,
    dry_run: bool,
    byte_by_byte: bool,
    selected_field: SetupField,
    status: String,
    preferred_candidates: Vec<PathBuf>,
    preferred_candidate_index: usize,
    preferred_list_state: ListState,
    missing_keys: Vec<String>,
    preferred_loading: bool,
    preferred_rx: Option<Receiver<Result<Vec<PathBuf>>>>,
    last_scanned_roots: Option<String>,
}

impl SetupField {
    fn label(self) -> &'static str {
        match self {
            Self::ScanRoots => "Scan paths",
            Self::PreferredBrowser => "Preferred folder browser",
            Self::DryRun => "Dry run",
            Self::ByteByByte => "Byte-by-byte verification",
            Self::Save => "Save",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::ScanRoots => Self::PreferredBrowser,
            Self::PreferredBrowser => Self::DryRun,
            Self::DryRun => Self::ByteByByte,
            Self::ByteByByte => Self::Save,
            Self::Save => Self::ScanRoots,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::ScanRoots => Self::Save,
            Self::PreferredBrowser => Self::ScanRoots,
            Self::DryRun => Self::PreferredBrowser,
            Self::ByteByByte => Self::DryRun,
            Self::Save => Self::ByteByByte,
        }
    }

    fn is_toggle(self) -> bool {
        matches!(self, Self::DryRun | Self::ByteByByte)
    }
}

impl SetupState {
    fn new(config_path: PathBuf, defaults: &ResolvedConfig, missing_keys: &[&str]) -> Self {
        let roots_input = join_paths(defaults.scan_roots());
        let preferred_input = join_paths(defaults.preferred_folders());
        let status = if missing_keys.is_empty() {
            format!(
                "Config will be written to {}.",
                config_path.display()
            )
        } else {
            format!(
                "Missing config keys: {}. Review and save to {}.",
                missing_keys.join(", "),
                config_path.display()
            )
        };

        Self {
            config_path,
            roots_input,
            preferred_input,
            dry_run: defaults.dry_run(),
            byte_by_byte: defaults.byte_by_byte(),
            selected_field: SetupField::ScanRoots,
            status,
            preferred_candidates: Vec::new(),
            preferred_candidate_index: 0,
            preferred_list_state: ListState::default(),
            missing_keys: missing_keys.iter().map(|s| s.to_string()).collect(),
            preferred_loading: false,
            preferred_rx: None,
            last_scanned_roots: None,
        }
    }

    fn selected_input_mut(&mut self) -> Option<&mut String> {
        match self.selected_field {
            SetupField::ScanRoots => Some(&mut self.roots_input),
            SetupField::PreferredBrowser | SetupField::DryRun | SetupField::ByteByByte | SetupField::Save => None,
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

    fn toggle_byte_by_byte(&mut self) {
        self.byte_by_byte = !self.byte_by_byte;
        self.status = if self.byte_by_byte {
            "Byte-by-byte verification enabled. Slower but guarantees exact matches.".to_string()
        } else {
            "Hash-only mode. Faster, relies on BLAKE3 hash (collision is practically impossible)."
                .to_string()
        };
    }

    fn toggle_current_field(&mut self) {
        match self.selected_field {
            SetupField::DryRun => self.toggle_dry_run(),
            SetupField::ByteByByte => self.toggle_byte_by_byte(),
            _ => {}
        }
    }

    fn refresh_preferred_candidates_if_needed(&mut self) {
        if matches!(self.selected_field, SetupField::PreferredBrowser) {
            let already_current = self
                .last_scanned_roots
                .as_ref()
                .is_some_and(|last| *last == self.roots_input);
            if !already_current {
                self.refresh_preferred_candidates();
            }
        }
    }

    fn refresh_preferred_candidates(&mut self) {
        let base_dir = self
            .config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let roots_input = self.roots_input.clone();
        self.last_scanned_roots = Some(roots_input.clone());
        let (tx, rx) = unbounded();
        self.preferred_loading = true;
        self.preferred_rx = Some(rx);
        self.status = "Scanning folders...".to_string();
        std::thread::spawn(move || {
            let result = discover_preferred_candidates(&base_dir, &roots_input);
            let _ = tx.send(result);
        });
    }

    #[cfg(test)]
    fn wait_preferred_result(&mut self) {
        if let Some(rx) = self.preferred_rx.take() {
            if let Ok(result) = rx.recv() {
                self.preferred_loading = false;
                self.apply_preferred_result(result);
            }
        }
    }

    fn drain_preferred_result(&mut self) {
        let Some(rx) = &self.preferred_rx else {
            return;
        };
        let Ok(result) = rx.try_recv() else {
            return;
        };
        self.preferred_loading = false;
        self.preferred_rx = None;
        self.apply_preferred_result(result);
    }

    fn apply_preferred_result(&mut self, result: Result<Vec<PathBuf>>) {
        match result {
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
                self.sync_preferred_list_state();
            }
            Err(error) => {
                self.preferred_candidates.clear();
                self.preferred_candidate_index = 0;
                self.sync_preferred_list_state();
                self.status = error.to_string();
            }
        }
    }

    fn move_candidate_up(&mut self) {
        if self.selected_field == SetupField::PreferredBrowser {
            if self.preferred_candidate_index > 0 {
                self.preferred_candidate_index -= 1;
                self.sync_preferred_list_state();
            } else {
                self.move_previous();
            }
        }
    }

    fn move_candidate_down(&mut self) {
        if self.selected_field == SetupField::PreferredBrowser {
            if self.preferred_candidate_index + 1 < self.preferred_candidates.len() {
                self.preferred_candidate_index += 1;
                self.sync_preferred_list_state();
            } else {
                self.move_next();
            }
        }
    }

    fn sync_preferred_list_state(&mut self) {
        if self.preferred_candidates.is_empty() {
            self.preferred_list_state.select(None);
        } else {
            self.preferred_list_state
                .select(Some(self.preferred_candidate_index));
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
            byte_by_byte: self.byte_by_byte,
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

        terminal.draw(|frame| match &mut app.mode {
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
    missing_keys: &[&str],
) -> Result<ResolvedConfig> {
    let mut setup = SetupState::new(config_path, defaults, missing_keys);

    loop {
        setup.drain_preferred_result();
        terminal.draw(|frame| draw_setup(frame, &mut setup))?;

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
        KeyCode::Left if !setup.selected_field.is_toggle() => {
            setup.move_previous();
            SetupAction::None
        }
        KeyCode::Right if !setup.selected_field.is_toggle() => {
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
        KeyCode::Left if setup.selected_field.is_toggle() => {
            setup.toggle_current_field();
            SetupAction::None
        }
        KeyCode::Right if setup.selected_field.is_toggle() => {
            setup.toggle_current_field();
            SetupAction::None
        }
        KeyCode::Enter => match setup.selected_field {
            SetupField::DryRun | SetupField::ByteByByte => {
                setup.toggle_current_field();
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
            if setup.selected_field.is_toggle() {
                setup.toggle_current_field();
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
                        group_list_state: ListState::default().with_selected(Some(0)),
                        file_list_state: ListState::default().with_selected(Some(0)),
                        status,
                        confirm: None,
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
        Mode::Review(review) => {
            if review.confirm.is_some() {
                match key {
                    KeyCode::Char('y') | KeyCode::Enter => {
                        let action = review.confirm.take().unwrap();
                        match action {
                            ConfirmAction::Quit => app.should_quit = true,
                            ConfirmAction::Apply { .. } => {
                                let mode = if app.dry_run {
                                    DeleteMode::DryRun
                                } else {
                                    DeleteMode::Delete
                                };
                                let old_mode =
                                    std::mem::replace(&mut app.mode, Mode::Scanning);
                                let Mode::Review(review) = old_mode else {
                                    unreachable!();
                                };
                                let delete_report =
                                    apply_deletions(&review.report.groups, mode)?;
                                app.mode = Mode::Finished(FinishedState {
                                    report: review.report,
                                    delete_report: Some(delete_report),
                                });
                            }
                        }
                    }
                    KeyCode::Char('n') | KeyCode::Esc => {
                        review.confirm = None;
                    }
                    _ => {}
                }
            } else {
                match key {
                    KeyCode::Char('q') | KeyCode::Esc => {
                        review.confirm = Some(ConfirmAction::Quit);
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        review.select_previous_group(app.dry_run);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        review.select_next_group(app.dry_run);
                    }
                    KeyCode::Left | KeyCode::Char('h') => {
                        review.select_previous_file(app.dry_run);
                    }
                    KeyCode::Right | KeyCode::Char('l') => {
                        review.select_next_file(app.dry_run);
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        review.confirm_selection(app.dry_run);
                    }
                    KeyCode::Char('n') => review.select_next_unresolved(app.dry_run),
                    KeyCode::Char('a') => {
                        if review.report.unresolved_groups() > 0 {
                            review.status = format!(
                                "{} group(s) still require a keep choice before deletion",
                                review.report.unresolved_groups()
                            );
                        } else {
                            review.confirm = Some(ConfirmAction::Apply { dry_run: app.dry_run });
                        }
                    }
                    _ => {}
                }
            }
        }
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
            self.sync_list_states();
            self.refresh_status(dry_run);
        }
    }

    fn select_next_group(&mut self, dry_run: bool) {
        if self.selected_group + 1 < self.report.groups.len() {
            self.selected_group += 1;
            self.selected_file = 0;
            self.sync_list_states();
            self.refresh_status(dry_run);
        }
    }

    fn select_previous_file(&mut self, dry_run: bool) {
        if self.selected_file > 0 {
            self.selected_file -= 1;
            self.sync_list_states();
            self.refresh_status(dry_run);
        }
    }

    fn select_next_file(&mut self, dry_run: bool) {
        if self.selected_file + 1 < self.current_group().files.len() {
            self.selected_file += 1;
            self.sync_list_states();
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
            self.sync_list_states();
            self.refresh_status(dry_run);
        }
    }

    fn sync_list_states(&mut self) {
        self.group_list_state.select(Some(self.selected_group));
        self.file_list_state.select(Some(self.selected_file));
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

fn draw_setup(frame: &mut ratatui::Frame<'_>, setup: &mut SetupState) {
    let area = frame.area();
    let instructions_height = if area.height < 24 { 5 } else { 7 };
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(instructions_height),
        Constraint::Min(10),
        Constraint::Length(3),
    ])
    .split(area);

    let title = Paragraph::new("Initial setup").block(
        Block::bordered()
            .title("Configuration Wizard"),
    );
    frame.render_widget(title, chunks[0]);

    let mut instruction_lines = Vec::new();
    if !setup.missing_keys.is_empty() {
        instruction_lines.push(Line::from(Span::styled(
            format!("Missing config keys: {}", setup.missing_keys.join(", ")),
            Style::default().fg(Color::Yellow),
        )));
    }
    instruction_lines.extend([
        Line::from("Review settings below, then save. Paths separated by ';'."),
        Line::from("Tab/Enter/Arrow keys: navigate  Space/Enter: toggle options"),
        Line::from("r: refresh folder browser  Esc: cancel setup"),
    ]);
    let instructions = Paragraph::new(instruction_lines)
    .wrap(Wrap { trim: true })
    .block(Block::bordered().title("How to use"));
    frame.render_widget(instructions, chunks[1]);

    let body = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(5),
        Constraint::Length(3),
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
    let browser_items = if setup.preferred_loading {
        vec![ListItem::new("Scanning folders...")]
    } else if setup.preferred_candidates.is_empty() {
        vec![ListItem::new(
            "No folders available. Add scan paths, then press r here.",
        )]
    } else {
        setup
            .preferred_candidates
            .iter()
            .map(|path| {
                let marked = selected_preferred.contains(path);
                let style = if marked {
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
    let browser_list = List::new(browser_items)
        .block(setup_block(
            "Preferred folder browser",
            setup.selected_field == SetupField::PreferredBrowser,
        ))
        .highlight_style(if setup.selected_field == SetupField::PreferredBrowser {
            active_fill_style()
        } else {
            Style::default()
        });
    frame.render_stateful_widget(browser_list, body[1], &mut setup.preferred_list_state);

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

    let byte_by_byte_style = if setup.selected_field == SetupField::ByteByByte {
        active_fill_style()
    } else {
        Style::default()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(
                "{} {}",
                if setup.byte_by_byte { "[x]" } else { "[ ]" },
                "Byte-by-byte verification"
            ),
            byte_by_byte_style,
        )))
        .block(setup_block(
            "Verification",
            setup.selected_field == SetupField::ByteByByte,
        )),
        body[3],
    );

    let save_style = if setup.selected_field == SetupField::Save {
        active_fill_style()
    } else {
        Style::default().bold()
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
        body[4],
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
        .block(Block::bordered().title("Status")),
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
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(8),
        Constraint::Min(3),
    ])
    .split(area);

    let title = Paragraph::new("Exact image duplicate scan")
        .block(Block::bordered().title("Status"));
    frame.render_widget(title, chunks[0]);

    let gauge = Gauge::default()
        .block(Block::bordered().title("Progress"))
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
        .block(Block::bordered().title("Details"));
    frame.render_widget(paragraph, chunks[2]);
}

fn draw_review(frame: &mut ratatui::Frame<'_>, review: &mut ReviewState) {
    let area = frame.area();
    let chunks = Layout::vertical([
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
    .block(Block::bordered().title("Scan Summary"));
    frame.render_widget(summary, chunks[0]);

    let content = Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(chunks[1]);

    let group_items = review
        .report
        .groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            let marker = if group.unresolved() { "!" } else { " " };
            let text = format!(
                "[{marker}] Group {} | {} files | {}",
                index + 1,
                group.files.len(),
                format_bytes(group.reclaimable_bytes())
            );
            let style = if group.unresolved() {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            };
            ListItem::new(text).style(style)
        })
        .collect::<Vec<_>>();
    let groups = List::new(group_items)
        .block(Block::bordered().title(format!(
            "Duplicate Groups ({}/{})",
            review.selected_group + 1,
            review.report.groups.len()
        )))
        .highlight_symbol("> ")
        .highlight_style(Style::default().bg(Color::DarkGray).fg(Color::White));
    frame.render_stateful_widget(groups, content[0], &mut review.group_list_state);

    let current_group = review.current_group();
    let file_items = current_group
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| make_file_item(index, file, current_group))
        .collect::<Vec<_>>();
    let files = List::new(file_items)
        .block(Block::bordered().title(format!(
            "Files ({}/{})",
            review.selected_file + 1,
            current_group.files.len()
        )))
        .highlight_symbol("> ")
        .highlight_style(Style::default().bg(Color::DarkGray).fg(Color::White));
    frame.render_stateful_widget(files, content[1], &mut review.file_list_state);

    let footer = Paragraph::new(vec![
        Line::from(review.status.clone()),
        Line::from(
            "Up/Down: groups  Left/Right: files  Enter: keep selected  n: next unresolved  a: apply action  q: quit",
        ),
    ])
    .wrap(Wrap { trim: true })
    .block(Block::bordered().title("Review"));
    frame.render_widget(footer, chunks[2]);

    if let Some(action) = review.confirm {
        draw_confirm_modal(frame, action, review);
    }
}

fn draw_confirm_modal(
    frame: &mut ratatui::Frame<'_>,
    action: ConfirmAction,
    review: &ReviewState,
) {
    let area = centered_rect(50, 30, frame.area());

    let (title, lines) = match action {
        ConfirmAction::Quit => (
            "Quit",
            vec![
                Line::from("Are you sure you want to quit?"),
                Line::from("Any unsaved changes will be lost."),
                Line::from(""),
                Line::from(Span::styled(
                    "y / Enter: confirm    n / Esc: cancel",
                    Style::default().fg(Color::DarkGray),
                )),
            ],
        ),
        ConfirmAction::Apply { dry_run } => {
            let (verb, warning) = if dry_run {
                ("simulate deletion of", "Dry run mode: no files will be removed.")
            } else {
                ("delete", "This action cannot be undone.")
            };
            (
                "Confirm",
                vec![
                    Line::from(format!(
                        "About to {} {} file(s) ({})",
                        verb,
                        review.report.duplicate_files,
                        format_bytes(review.report.reclaimable_bytes),
                    )),
                    Line::from(warning),
                    Line::from(""),
                    Line::from(Span::styled(
                        "y / Enter: confirm    n / Esc: cancel",
                        Style::default().fg(Color::DarkGray),
                    )),
                ],
            )
        }
    };

    let block = Block::bordered()
        .title(title)
        .border_style(Style::default().fg(Color::Yellow));
    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: true })
        .block(block);

    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(paragraph, area);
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
        .block(Block::bordered().title("Summary"));
    frame.render_widget(paragraph, area);
}

fn draw_error(frame: &mut ratatui::Frame<'_>, message: &str) {
    let area = centered_rect(80, 40, frame.area());
    let paragraph = Paragraph::new(vec![
        Line::from(Span::styled(
            "The scan failed.",
            Style::default().fg(Color::Red).bold(),
        )),
        Line::from(""),
        Line::from(message.to_string()),
        Line::from(""),
        Line::from("Press Enter, Esc, or q to exit."),
    ])
    .wrap(Wrap { trim: true })
    .block(Block::bordered().title("Error"));
    frame.render_widget(paragraph, area);
}

fn make_file_item(
    index: usize,
    file: &DuplicateFile,
    group: &DuplicateGroup,
) -> ListItem<'static> {
    let keep = index == group.keep_index;
    let action = if keep { "KEEP" } else { "DROP" };
    let preferred = if file.preferred { " preferred" } else { "" };
    let text = format!(
        "{action:<4} | {} | {}{}",
        format_bytes(file.size),
        file.path.display(),
        preferred
    );
    let style = if keep {
        Style::default().fg(Color::Green).bold()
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
    let vertical = Layout::vertical([Constraint::Percentage(percent_y)])
        .flex(Flex::Center)
        .split(area);

    Layout::horizontal([Constraint::Percentage(percent_x)])
        .flex(Flex::Center)
        .split(vertical[0])[0]
}

fn accepts_key_event(kind: KeyEventKind) -> bool {
    matches!(kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

fn setup_block(title: &'static str, selected: bool) -> Block<'static> {
    let block = Block::bordered().title(if selected {
        Span::styled(
            title,
            Style::default()
                .fg(Color::Green)
                .bold(),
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
        .bold()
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
            group_list_state: ListState::default().with_selected(Some(0)),
            file_list_state: ListState::default().with_selected(Some(1)),
            status: String::new(),
            confirm: None,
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
            group_list_state: ListState::default().with_selected(Some(0)),
            file_list_state: ListState::default().with_selected(Some(0)),
            status: String::new(),
            confirm: None,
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
            &[],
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
            &[],
        );
        setup.roots_input = "scan".to_string();
        setup.selected_field = SetupField::PreferredBrowser;
        setup.refresh_preferred_candidates();
        setup.wait_preferred_result();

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
            &[],
        );
        setup.selected_field = SetupField::PreferredBrowser;
        setup.preferred_candidates = vec![PathBuf::from("scan"), PathBuf::from("scan\\keep")];
        setup.preferred_candidate_index = 0;

        handle_setup_key_event(&mut setup, KeyCode::Up);

        assert_eq!(setup.selected_field, SetupField::ScanRoots);
    }
}
