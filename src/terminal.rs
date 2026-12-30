use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, path::Path, path::PathBuf};

use anyhow::{Context, Result};
use cpui::{App, Color, Font, Key, Rect, Shortcut, Sizing, Ui, Waker};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::config::{Config, TerminalColors};

enum ReaderEvent {
    Output(Vec<u8>),
    Error(String),
    ChildMonitorError(String),
    ConfigReload(std::result::Result<Config, String>),
    Closed,
    ShellExited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CellPosition {
    row: u16,
    column: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellSelection {
    anchor: CellPosition,
    focus: CellPosition,
}

struct CursorTrail {
    position: (u16, u16),
    moved_at: Instant,
}

const CURSOR_SMEAR_DURATION: Duration = Duration::from_millis(180);
const CURSOR_SMEAR_FRAME_INTERVAL: Duration = Duration::from_millis(16);

impl CellSelection {
    fn bounds(self) -> (CellPosition, CellPosition) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

#[derive(Clone, Copy)]
struct TerminalGeometry {
    rect: Rect,
    cell_width: f32,
    cell_height: f32,
    rows: usize,
    columns: usize,
}

impl TerminalGeometry {
    fn cell_at(self, pointer: (f32, f32), clamp: bool) -> Option<CellPosition> {
        if !clamp
            && (pointer.0 < self.rect.x
                || pointer.1 < self.rect.y
                || pointer.0 >= self.rect.x + self.rect.w
                || pointer.1 >= self.rect.y + self.rect.h)
        {
            return None;
        }
        let column = ((pointer.0 - self.rect.x) / self.cell_width).floor() as isize;
        let row = ((pointer.1 - self.rect.y) / self.cell_height).floor() as isize;
        Some(CellPosition {
            row: row.clamp(0, self.rows.saturating_sub(1) as isize) as u16,
            column: column.clamp(0, self.columns.saturating_sub(1) as isize) as u16,
        })
    }
}

#[derive(PartialEq, Eq)]
struct ConfigFileState {
    modified: Option<SystemTime>,
    length: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
enum DsrRequest {
    Status,
    CursorPosition,
}

#[derive(Default)]
struct DsrScanner {
    tail: Vec<u8>,
}

impl DsrScanner {
    fn scan(&mut self, bytes: &[u8]) -> Vec<DsrRequest> {
        let mut scan = std::mem::take(&mut self.tail);
        scan.extend_from_slice(bytes);

        let requests = scan
            .windows(4)
            .filter_map(|sequence| {
                if sequence == b"\x1b[5n" {
                    Some(DsrRequest::Status)
                } else if sequence == b"\x1b[6n" {
                    Some(DsrRequest::CursorPosition)
                } else {
                    None
                }
            })
            .collect();
        self.tail.extend(scan.iter().rev().take(3).rev());
        requests
    }
}

pub struct TerminalApp {
    config: Config,
    debug: bool,
    draggable_title_bar: bool,
    colors: TerminalColors,
    parser: vt100::Parser,
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    child_monitor_stop: Arc<AtomicBool>,
    config_monitor_stop: Arc<AtomicBool>,
    output: mpsc::Receiver<ReaderEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    status: Option<String>,
    input_bytes: usize,
    output_bytes: usize,
    dsr_scanner: DsrScanner,
    dimensions: (u16, u16),
    selection: Option<CellSelection>,
    selecting: bool,
    scroll_remainder: f32,
    cursor_trail: VecDeque<CursorTrail>,
}

impl TerminalApp {
    pub fn new(
        config: Config,
        debug: bool,
        draggable_title_bar: bool,
        config_path: Option<PathBuf>,
    ) -> Result<Self> {
        let colors = config.terminal_colors()?;
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("opening a pseudoterminal")?;

        let (shell, args) = config.shell_command();
        let mut command = CommandBuilder::new(shell);
        for arg in args {
            command.arg(arg);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "procterm");
        let child = pair
            .slave
            .spawn_command(command)
            .context("starting the configured shell")?;
        let child = Arc::new(Mutex::new(child));
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().context("opening PTY reader")?;
        let writer = pair.master.take_writer().context("opening PTY writer")?;
        let (sender, output) = mpsc::channel();
        let waker = Arc::new(Mutex::new(None));
        let child_monitor_stop = Arc::new(AtomicBool::new(false));
        let config_monitor_stop = Arc::new(AtomicBool::new(false));
        spawn_reader(reader, sender.clone(), Arc::clone(&waker));
        spawn_child_monitor(
            Arc::clone(&child),
            sender.clone(),
            Arc::clone(&waker),
            Arc::clone(&child_monitor_stop),
        )?;
        if let Some(path) = config_path {
            spawn_config_monitor(
                path,
                sender,
                Arc::clone(&waker),
                Arc::clone(&config_monitor_stop),
            )?;
        }

        Ok(Self {
            parser: vt100::Parser::new(24, 80, config.scrollback),
            config,
            debug,
            draggable_title_bar,
            colors,
            writer,
            master: pair.master,
            child,
            child_monitor_stop,
            config_monitor_stop,
            output,
            waker,
            status: None,
            input_bytes: 0,
            output_bytes: 0,
            dsr_scanner: DsrScanner::default(),
            dimensions: (24, 80),
            selection: None,
            selecting: false,
            scroll_remainder: 0.0,
            cursor_trail: VecDeque::new(),
        })
    }

    fn send(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Err(error) = self.writer.write_all(bytes).and_then(|()| self.writer.flush()) {
            self.status = Some(format!("PTY write failed: {error}"));
        } else {
            self.input_bytes = self.input_bytes.saturating_add(bytes.len());
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) -> bool {
        if self.dimensions == (rows, cols) {
            return false;
        }
        match self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            Ok(()) => {
                self.parser.screen_mut().set_size(rows, cols);
                self.dimensions = (rows, cols);
                true
            }
            Err(error) => {
                self.status = Some(format!("PTY resize failed: {error}"));
                false
            }
        }
    }

    fn render_terminal(&mut self, ui: &mut Ui<'_>) -> cpui::Response {
        let font_size = self.config.font_size;
        let font = Font::mono(font_size);
        let parser = &self.parser;
        let colors = self.colors;
        let selection = self.selection;
        let show_cursor = parser.screen().scrollback() == 0;
        let now = Instant::now();
        let smear_enabled = self.config.theme.cursor_smear;
        if smear_enabled && show_cursor {
            self.cursor_trail
                .retain(|trail| now.duration_since(trail.moved_at) < CURSOR_SMEAR_DURATION);
        } else {
            self.cursor_trail.clear();
        }
        let cursor_trail = &self.cursor_trail;
        let active_smear = !cursor_trail.is_empty();
        let mut resized = None;
        let mut geometry = None;

        let response = ui
            .canvas(Sizing::FILL, Sizing::FILL)
            .track_pointer()
            .paint(|p| {
                let (width, height) = p.size();
                let cell_width = p.measure(font, "0").max(1.0);
                let cell_height = font_size * 1.45;
                let columns = ((width / cell_width).floor() as usize).clamp(2, u16::MAX as usize);
                let rows =
                    ((height / cell_height).floor() as usize).clamp(1, u16::MAX as usize);
                resized = Some((rows as u16, columns as u16));

                p.rect(Rect::new(0.0, 0.0, width, height), colors.background);

                let screen = parser.screen();
                let (screen_rows, screen_columns) = screen.size();
                let visible_rows = rows.min(screen_rows as usize);
                let visible_columns = columns.min(screen_columns as usize);
                geometry = Some((cell_width, cell_height, visible_rows, visible_columns));

                for row in 0..visible_rows {
                    draw_row_backgrounds(
                        p,
                        screen,
                        row as u16,
                        visible_columns as u16,
                        cell_width,
                        cell_height,
                        colors,
                    );
                }

                if let Some(selection) = selection {
                    draw_selection(
                        p,
                        selection,
                        visible_rows,
                        visible_columns,
                        cell_width,
                        cell_height,
                        colors.foreground,
                    );
                }

                for row in 0..visible_rows {
                    draw_row(
                        p,
                        screen,
                        row as u16,
                        visible_columns as u16,
                        cell_width,
                        cell_height,
                        font,
                        colors,
                    );
                }

                let cursor = screen.cursor_position();
                if show_cursor && !screen.hide_cursor() {
                    let (row, column) = cursor;
                    if usize::from(row) < visible_rows && usize::from(column) < visible_columns {
                        let x = f32::from(column) * cell_width;
                        let y = f32::from(row) * cell_height;
                        for trail in cursor_trail {
                            let (trail_row, trail_column) = trail.position;
                            if usize::from(trail_row) >= visible_rows
                                || usize::from(trail_column) >= visible_columns
                            {
                                continue;
                            }
                            let age = now.duration_since(trail.moved_at);
                            let opacity = 0.4
                                * (1.0
                                    - age.as_secs_f32()
                                        / CURSOR_SMEAR_DURATION.as_secs_f32());
                            p.rect(
                                Rect::new(
                                    f32::from(trail_column) * cell_width,
                                    f32::from(trail_row) * cell_height,
                                    cell_width,
                                    cell_height,
                                ),
                                colors.cursor.alpha(opacity),
                            );
                        }
                        p.rect(
                            Rect::new(x, y, cell_width, cell_height),
                            colors.cursor,
                        );
                        if let Some(cell) = screen.cell(row, column) {
                            p.text(
                                font,
                                (x, y),
                                cell.contents(),
                                colors.background,
                            );
                        }
                    }
                }
            });

        if active_smear {
            ui.request_repaint_after(CURSOR_SMEAR_FRAME_INTERVAL);
        }

        if let Some((cell_width, cell_height, rows, columns)) = geometry
            && rows > 0
            && columns > 0
        {
            let geometry = TerminalGeometry {
                rect: response.rect(),
                cell_width,
                cell_height,
                rows,
                columns,
            };
            let (pressed, down, released, pointer, scroll) = {
                let input = ui.input();
                (
                    input.pressed,
                    input.down,
                    input.released,
                    input.pointer,
                    input.scroll,
                )
            };

            if pressed
                && response.hovered()
                && let Some(position) = pointer.and_then(|at| geometry.cell_at(at, false))
            {
                self.selection = Some(CellSelection {
                    anchor: position,
                    focus: position,
                });
                self.selecting = true;
            }
            if self.selecting {
                if let Some(pointer) = pointer {
                    if let Some(mut selection) = self.selection {
                        selection.focus =
                            geometry.cell_at(pointer, true).unwrap_or(selection.focus);
                        self.selection = Some(selection);
                    }
                }
                if released || !down {
                    self.selecting = false;
                }
            }
            if response.hovered() {
                let rows = scrollback_rows(-scroll, cell_height, &mut self.scroll_remainder);
                if rows != 0 {
                    let current = self.parser.screen().scrollback() as isize;
                    let target = current.saturating_add(rows).max(0) as usize;
                    self.parser.screen_mut().set_scrollback(target);
                    if self.parser.screen().scrollback() == current as usize {
                        self.scroll_remainder = 0.0;
                    } else {
                        ui.request_repaint();
                    }
                }
            }
            if pressed || down || released {
                ui.request_repaint();
            }
        }

        if let Some((rows, columns)) = resized {
            if self.resize(rows, columns) {
                ui.request_repaint();
            }
        }

        response
    }

    fn handle_input(&mut self, ui: &mut Ui<'_>) {
        let copy_shortcut = Shortcut::new('c').ctrl().shift();
        let copy_selection = ui.shortcut_pressed(copy_shortcut);
        if copy_selection && let Some(selection) = self.selection {
            let text = selection_text(self.parser.screen(), selection);
            if !text.is_empty() {
                ui.copy_text(text);
            }
        }

        let text = ui.input().text.clone();
        let mut sent_input = !text.is_empty();
        self.send(text.as_bytes());
        let screen = self.parser.screen();
        let application_cursor = screen.application_cursor();
        let keys = [
            (Key::Enter, b"\r".as_slice()),
            (Key::Backspace, b"\x7f"),
            (Key::Delete, b"\x1b[3~"),
            (Key::Insert, b"\x1b[2~"),
            (Key::Tab, b"\t"),
            (Key::Escape, b"\x1b"),
            (Key::Up, if application_cursor { b"\x1bOA" } else { b"\x1b[A" }),
            (Key::Down, if application_cursor { b"\x1bOB" } else { b"\x1b[B" }),
            (Key::Right, if application_cursor { b"\x1bOC" } else { b"\x1b[C" }),
            (Key::Left, if application_cursor { b"\x1bOD" } else { b"\x1b[D" }),
            (Key::WordRight, b"\x1b[1;5C"),
            (Key::WordLeft, b"\x1b[1;5D"),
            (Key::Home, b"\x1b[H"),
            (Key::End, b"\x1b[F"),
            (Key::PageUp, b"\x1b[5~"),
            (Key::PageDown, b"\x1b[6~"),
            (Key::Copy, b"\x03"),
            (Key::Cut, b"\x18"),
            (Key::Undo, b"\x1a"),
            (Key::Redo, b"\x1a"),
            (Key::SelectAll, b"\x01"),
            (Key::F1, b"\x1bOP"),
            (Key::F2, b"\x1bOQ"),
            (Key::F3, b"\x1bOR"),
            (Key::F4, b"\x1bOS"),
            (Key::F5, b"\x1b[15~"),
            (Key::F6, b"\x1b[17~"),
            (Key::F7, b"\x1b[18~"),
            (Key::F8, b"\x1b[19~"),
            (Key::F9, b"\x1b[20~"),
            (Key::F10, b"\x1b[21~"),
            (Key::F11, b"\x1b[23~"),
            (Key::F12, b"\x1b[24~"),
        ];
        for (key, sequence) in keys {
            if key == Key::Copy && copy_selection {
                continue;
            }
            if ui.key_pressed(key) {
                sent_input = true;
                self.send(sequence);
            }
        }

        for (letter, control) in ('a'..='z').zip(1_u8..=26) {
            if matches!(letter, 'a' | 'c' | 'v' | 'x' | 'y' | 'z') {
                continue;
            }
            if ui.shortcut_pressed(Shortcut::new(letter).ctrl()) {
                sent_input = true;
                self.send(&[control]);
            }
        }
        if sent_input {
            self.selection = None;
            ui.request_repaint();
        }
    }
}

impl App for TerminalApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.clear_focus();
        let mut drag_bar_background = self.colors.background;
        drag_bar_background.a = drag_bar_background.a.max(0.01);

        ui.column().fill().children(|ui| {
            if self.draggable_title_bar {
                let (_, drag_area) = ui
                    .row()
                    .w_fill()
                    .h(28)
                    .bg(drag_bar_background)
                    .children_with_response(|_| {});
                if drag_area.pressed() {
                    ui.drag_window();
                }
            }

            ui.column().fill().children(|ui| {
                if self.debug || self.status.is_some() {
                    ui.text(self.status.as_deref().map_or_else(
                        || {
                            format!(
                                "PTY sent {} B, received {} B",
                                self.input_bytes, self.output_bytes,
                            )
                        },
                        str::to_owned,
                    ))
                    .text_sm()
                    .muted();
                }
                ui.column().fill().children(|ui| {
                    self.render_terminal(ui);
                });
                self.handle_input(ui);
            });
        });
    }

    fn update(&mut self, app: &mut cpui::AppControl<'_>) {
        if app.windows().is_empty() {
            app.quit();
            return;
        }

        *self.waker.lock().expect("terminal waker mutex poisoned") = Some(app.waker());

        while let Ok(event) = self.output.try_recv() {
            match event {
                ReaderEvent::Output(bytes) => {
                    let requests = self.dsr_scanner.scan(&bytes);
                    self.output_bytes = self.output_bytes.saturating_add(bytes.len());
                    let previous_cursor = self.parser.screen().cursor_position();
                    self.parser.process(&bytes);
                    let screen = self.parser.screen();
                    let current_cursor = screen.cursor_position();
                    if screen.hide_cursor() || !self.config.theme.cursor_smear {
                        self.cursor_trail.clear();
                    } else if previous_cursor != current_cursor {
                        self.cursor_trail.push_back(CursorTrail {
                            position: previous_cursor,
                            moved_at: Instant::now(),
                        });
                        while self.cursor_trail.len() > 12 {
                            self.cursor_trail.pop_front();
                        }
                    }
                    for request in requests {
                        match request {
                            DsrRequest::Status => self.send(b"\x1b[0n"),
                            DsrRequest::CursorPosition => {
                                let (row, column) = self.parser.screen().cursor_position();
                                let response = format!("\x1b[{};{}R", row + 1, column + 1);
                                self.send(response.as_bytes());
                            }
                        }
                    }
                }
                ReaderEvent::Error(error) => self.status = Some(format!("PTY read failed: {error}")),
                ReaderEvent::ChildMonitorError(error) => {
                    self.status = Some(format!("Could not check shell process: {error}"));
                }
                ReaderEvent::ConfigReload(Ok(config)) => {
                    match config.terminal_colors() {
                        Ok(colors) => {
                            self.config = config;
                            self.colors = colors;
                            if self.status.as_deref().is_some_and(|message| {
                                message.starts_with("Config reload failed:")
                            }) {
                                self.status = None;
                            }
                        }
                        Err(error) => {
                            self.status = Some(format!("Config reload failed: {error:#}"));
                        }
                    }
                }
                ReaderEvent::ConfigReload(Err(error)) => {
                    self.status = Some(format!("Config reload failed: {error}"));
                }
                ReaderEvent::Closed => {
                    app.quit();
                    return;
                }
                ReaderEvent::ShellExited => {
                    app.quit();
                    return;
                }
            };
        }
    }
}

impl Drop for TerminalApp {
    fn drop(&mut self) {
        self.child_monitor_stop.store(true, Ordering::Relaxed);
        self.config_monitor_stop.store(true, Ordering::Relaxed);
        let mut child = self.child.lock().expect("terminal child mutex poisoned");
        match child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = child.kill() {
                    eprintln!("could not stop shell process: {error}");
                }
            }
            Err(error) => eprintln!("could not check shell process before closing: {error}"),
        }
    }
}

fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    sender: mpsc::Sender<ReaderEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
) {
    thread::Builder::new()
        .name("procterm-pty-reader".into())
        .spawn(move || {
            let mut buffer = [0_u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        let _ = sender.send(ReaderEvent::Closed);
                        notify(&waker);
                        break;
                    }
                    Ok(count) => {
                        if sender.send(ReaderEvent::Output(buffer[..count].to_vec())).is_err() {
                            break;
                        }
                        notify(&waker);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
                        ) =>
                    {
                        let _ = sender.send(ReaderEvent::Closed);
                        notify(&waker);
                        break;
                    }
                    Err(error) => {
                        let _ = sender.send(ReaderEvent::Error(error.to_string()));
                        notify(&waker);
                        break;
                    }
                }
            }
        })
        .expect("could not spawn PTY reader thread");
}

fn spawn_child_monitor(
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    sender: mpsc::Sender<ReaderEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    thread::Builder::new()
        .name("procterm-child-monitor".into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let result = child
                    .lock()
                    .expect("terminal child mutex poisoned")
                    .try_wait();
                match result {
                    Ok(Some(_)) => {
                        let _ = sender.send(ReaderEvent::ShellExited);
                        notify(&waker);
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(50)),
                    Err(error) => {
                        let _ = sender.send(ReaderEvent::ChildMonitorError(error.to_string()));
                        notify(&waker);
                        break;
                    }
                }
            }
        })
        .context("starting shell process monitor")?;
    Ok(())
}

fn config_file_state(path: &Path) -> ConfigFileState {
    match fs::metadata(path) {
        Ok(metadata) => ConfigFileState {
            modified: metadata.modified().ok(),
            length: Some(metadata.len()),
        },
        Err(_) => ConfigFileState {
            modified: None,
            length: None,
        },
    }
}

fn spawn_config_monitor(
    path: PathBuf,
    sender: mpsc::Sender<ReaderEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    thread::Builder::new()
        .name("procterm-config-monitor".into())
        .spawn(move || {
            let mut previous = config_file_state(&path);
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(500));
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                let current = config_file_state(&path);
                if current == previous {
                    continue;
                }
                previous = current;

                let result = Config::load(Some(&path)).map_err(|error| format!("{error:#}"));
                if sender.send(ReaderEvent::ConfigReload(result)).is_err() {
                    break;
                }
                notify(&waker);
            }
        })
        .context("starting config file monitor")?;
    Ok(())
}

fn notify(waker: &Arc<Mutex<Option<Waker>>>) {
    if let Some(waker) = waker
        .lock()
        .expect("terminal waker mutex poisoned")
        .as_ref()
        .cloned()
    {
        waker.wake();
    }
}

fn scrollback_rows(scroll: f32, cell_height: f32, remainder: &mut f32) -> isize {
    if !scroll.is_finite() || !cell_height.is_finite() || cell_height <= 0.0 {
        return 0;
    }

    let total = *remainder + scroll;
    if !total.is_finite() {
        *remainder = 0.0;
        return 0;
    }

    let rows = (total / cell_height).trunc() as isize;
    *remainder = total - rows as f32 * cell_height;
    rows
}

fn draw_selection(
    painter: &mut cpui::Painter<'_>,
    selection: CellSelection,
    rows: usize,
    columns: usize,
    cell_width: f32,
    cell_height: f32,
    color: Color,
) {
    if rows == 0 || columns == 0 {
        return;
    }
    let (mut start, mut end) = selection.bounds();
    start.row = start.row.min((rows - 1) as u16);
    start.column = start.column.min((columns - 1) as u16);
    end.row = end.row.min((rows - 1) as u16);
    end.column = end.column.min((columns - 1) as u16);
    let first_row = usize::from(start.row);
    let last_row = usize::from(end.row);
    for row in first_row..=last_row {
        let start_column = if row == first_row {
            usize::from(start.column)
        } else {
            0
        };
        let end_column = if row == last_row {
            usize::from(end.column).saturating_add(1)
        } else {
            columns
        }
        .min(columns);
        if start_column >= end_column {
            continue;
        }
        painter.rect(
            Rect::new(
                start_column as f32 * cell_width,
                row as f32 * cell_height,
                (end_column - start_column) as f32 * cell_width,
                cell_height,
            ),
            color.alpha(0.3),
        );
    }
}

fn selection_text(screen: &vt100::Screen, selection: CellSelection) -> String {
    let (screen_rows, screen_columns) = screen.size();
    if screen_rows == 0 || screen_columns == 0 {
        return String::new();
    }
    let (mut start, mut end) = selection.bounds();
    start.row = start.row.min(screen_rows - 1);
    start.column = start.column.min(screen_columns - 1);
    end.row = end.row.min(screen_rows - 1);
    end.column = end.column.min(screen_columns - 1);
    let mut lines = Vec::new();

    for row in start.row..=end.row {
        let first_column = if row == start.row {
            start.column
        } else {
            0
        };
        let final_column = if row == end.row {
            end.column
        } else {
            screen_columns - 1
        };
        let mut line = String::new();
        for column in first_column..=final_column {
            let Some(cell) = screen.cell(row, column) else {
                line.push(' ');
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            if cell.has_contents() {
                line.push_str(cell.contents());
            } else {
                line.push(' ');
            }
        }
        lines.push(line.trim_end().to_owned());
    }
    lines.join("\n")
}

fn draw_row(
    painter: &mut cpui::Painter<'_>,
    screen: &vt100::Screen,
    row: u16,
    columns: u16,
    cell_width: f32,
    cell_height: f32,
    base_font: Font,
    colors: TerminalColors,
) {
    let mut column = 0;
    while column < columns {
        let Some(first) = screen.cell(row, column) else {
            break;
        };
        let inverse = first.inverse();
        let raw_fg = if inverse { first.bgcolor() } else { first.fgcolor() };
        let foreground = colors.from_terminal_color(raw_fg, colors.foreground);
        let bold = first.bold();
        let dim = first.dim();
        let italic = first.italic();
        let underline = first.underline();
        let start = column;
        let mut text = String::new();

        while column < columns {
            let Some(cell) = screen.cell(row, column) else {
                break;
            };
            let cell_inverse = cell.inverse();
            let cell_fg = colors.from_terminal_color(
                if cell_inverse { cell.bgcolor() } else { cell.fgcolor() },
                colors.foreground,
            );
            if cell_fg != foreground
                || cell.bold() != bold
                || cell.dim() != dim
                || cell.italic() != italic
                || cell.underline() != underline
            {
                break;
            }
            if !cell.is_wide_continuation() {
                if cell.has_contents() {
                    text.push_str(cell.contents());
                } else {
                    text.push(' ');
                }
            }
            column += 1;
        }

        let x = f32::from(start) * cell_width;
        let y = f32::from(row) * cell_height;
        let run_width = f32::from(column - start) * cell_width;
        let mut font = base_font;
        if bold {
            font = font.bold();
        }
        if italic {
            font = font.italic();
        }
        let foreground = if dim {
            Color {
                r: foreground.r * 0.65,
                g: foreground.g * 0.65,
                b: foreground.b * 0.65,
                a: foreground.a,
            }
        } else {
            foreground
        };
        painter.text(font, (x, y), text, foreground);
        if underline {
            painter.line(
                (x, y + cell_height - 1.0),
                (x + run_width, y + cell_height - 1.0),
                1.0,
                foreground,
            );
        }

        if column == start {
            return;
        }
    }
}

fn draw_row_backgrounds(
    painter: &mut cpui::Painter<'_>,
    screen: &vt100::Screen,
    row: u16,
    columns: u16,
    cell_width: f32,
    cell_height: f32,
    colors: TerminalColors,
) {
    let mut column = 0;
    while column < columns {
        let Some(first) = screen.cell(row, column) else {
            break;
        };
        let inverse = first.inverse();
        let background = colors.from_terminal_color(
            if inverse { first.fgcolor() } else { first.bgcolor() },
            colors.background,
        );
        let start = column;

        while column < columns {
            let Some(cell) = screen.cell(row, column) else {
                break;
            };
            let inverse = cell.inverse();
            let cell_background = colors.from_terminal_color(
                if inverse { cell.fgcolor() } else { cell.bgcolor() },
                colors.background,
            );
            if cell_background != background {
                break;
            }
            column += 1;
        }

        let x = f32::from(start) * cell_width;
        let y = f32::from(row) * cell_height;
        let run_width = f32::from(column - start) * cell_width;
        painter.rect(
            Rect::new(x, y, run_width, cell_height),
            background,
        );

        if column == start {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CellPosition, CellSelection, DsrRequest, DsrScanner, scrollback_rows, selection_text,
    };

    #[test]
    fn dsr_scanner_handles_queries_split_across_reads() {
        let mut scanner = DsrScanner::default();

        assert!(scanner.scan(b"\x1b[").is_empty());
        assert_eq!(
            scanner.scan(b"6n\x1b[5n"),
            vec![DsrRequest::CursorPosition, DsrRequest::Status]
        );
    }

    #[test]
    fn selection_copies_inclusive_cells_across_rows() {
        let mut parser = vt100::Parser::new(2, 8, 0);
        parser.process(b"one\r\n two");
        let screen = parser.screen();
        let selection = CellSelection {
            anchor: CellPosition { row: 0, column: 1 },
            focus: CellPosition { row: 1, column: 3 },
        };

        assert_eq!(selection_text(screen, selection), "ne\n two");
        assert_eq!(
            selection_text(
                screen,
                CellSelection {
                    anchor: selection.focus,
                    focus: selection.anchor,
                }
            ),
            "ne\n two"
        );
    }

    #[test]
    fn scrollback_accumulates_partial_scrolls_and_supports_both_directions() {
        let mut remainder = 0.0;

        assert_eq!(scrollback_rows(-8.0, 16.0, &mut remainder), 0);
        assert_eq!(scrollback_rows(-8.0, 16.0, &mut remainder), -1);
        assert_eq!(scrollback_rows(16.0, 16.0, &mut remainder), 1);
        assert_eq!(remainder, 0.0);
    }
}
