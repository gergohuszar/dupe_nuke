use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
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
use crate::config::ResolvedConfig;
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

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    handle_key_event(&mut app, key.code)?;
                }
            }
        }

        app.tick = app.tick.wrapping_add(1);
    }

    Ok(())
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

    let group_items = review
        .report
        .groups
        .iter()
        .enumerate()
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
    let groups = List::new(group_items).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Duplicate Groups"),
    );
    frame.render_widget(groups, content[0]);

    let current_group = review.current_group();
    let file_items = current_group
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| make_file_item(index, file, current_group, review.selected_file))
        .collect::<Vec<_>>();
    let files = List::new(file_items).block(Block::default().borders(Borders::ALL).title("Files"));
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
}
