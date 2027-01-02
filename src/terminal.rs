use std::collections::VecDeque;
use std::io::{Read, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, path::Path, path::PathBuf};

use anyhow::{Context, Result};
use cpui::{App, Color, Font, Key, Rect, Shortcut, Sizing, Ui, Waker};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::backdrop::NativeBackdrop;
use crate::config::{Config, TerminalColors};

#[derive(Clone, Debug, PartialEq, Eq)]
struct HyperlinkSpan {
    row: u16,
    start_column: u16,
    end_column: u16,
    url: String,
    label: String,
}

#[derive(Clone, Debug, Default)]
struct TerminalCallbacks {
    allow_osc52_clipboard: bool,
    window_title: Option<String>,
    current_directory: Option<PathBuf>,
    pending_clipboard_text: Option<String>,
    shell_markers_seen: bool,
    at_shell_prompt: bool,
    active_hyperlink: Option<(String, (u16, u16))>,
    hyperlinks: Vec<HyperlinkSpan>,
}

impl vt100::Callbacks for TerminalCallbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.window_title = Some(sanitize_terminal_text(title, 256));
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _: &[u8], data: &[u8]) {
        if self.allow_osc52_clipboard {
            self.pending_clipboard_text = decode_base64_text(data);
        }
    }

    fn paste_from_clipboard(&mut self, _: &mut vt100::Screen, _: &[u8]) {}

    fn unhandled_osc(&mut self, screen: &mut vt100::Screen, params: &[&[u8]]) {
        let Some(command) = params.first().copied() else {
            return;
        };
        match command {
            b"7" if params.len() == 2 => {
                self.current_directory = parse_file_uri(params[1]);
            }
            b"133" if params.len() >= 2 => {
                self.shell_markers_seen = true;
                match params[1] {
                    b"A" | b"B" => self.at_shell_prompt = true,
                    b"C" => self.at_shell_prompt = false,
                    b"D" => self.at_shell_prompt = false,
                    _ => {}
                }
            }
            b"8" if params.len() >= 3 => {
                let (row, column) = screen.cursor_position();
                if let Some((url, (start_row, start_column))) = self.active_hyperlink.take() {
                    if screen.scrollback() == 0 {
                        self.hyperlinks.extend(hyperlink_spans(
                            screen,
                            (start_row, start_column),
                            (row, column),
                            url,
                        ));
                    }
                    if self.hyperlinks.len() > 4096 {
                        let remove_count = self.hyperlinks.len() - 4096;
                        self.hyperlinks.drain(..remove_count);
                    }
                }
                let uri = params[2..].iter().enumerate().fold(
                    Vec::new(),
                    |mut uri, (index, parameter)| {
                        if index > 0 {
                            uri.push(b';');
                        }
                        uri.extend_from_slice(parameter);
                        uri
                    },
                );
                if !uri.is_empty() {
                    let url = sanitize_terminal_text(&uri, 4096);
                    if valid_http_url(&url) {
                        self.active_hyperlink = Some((url, (row, column)));
                    }
                }
            }
            _ => {}
        }
    }
}

fn hyperlink_spans(
    screen: &vt100::Screen,
    start: (u16, u16),
    end: (u16, u16),
    url: String,
) -> Vec<HyperlinkSpan> {
    let (rows, columns) = screen.size();
    if rows == 0 || columns == 0 || end < start {
        return Vec::new();
    }
    (start.0..=end.0.min(rows - 1))
        .filter_map(|row| {
            let first = if row == start.0 { start.1 } else { 0 };
            let exclusive_end = if row == end.0 { end.1 } else { columns }.min(columns);
            (exclusive_end > first).then(|| HyperlinkSpan {
                row,
                start_column: first,
                end_column: exclusive_end - 1,
                url: url.clone(),
                label: screen_text_in_range(screen, row, first, exclusive_end - 1),
            })
        })
        .collect()
}

fn screen_text_in_range(screen: &vt100::Screen, row: u16, start: u16, end: u16) -> String {
    let mut text = String::new();
    for column in start..=end {
        if let Some(cell) = screen.cell(row, column)
            && !cell.is_wide_continuation()
        {
            if cell.has_contents() {
                text.push_str(cell.contents());
            } else {
                text.push(' ');
            }
        }
    }
    text
}

fn hyperlink_at(
    screen: &vt100::Screen,
    links: &[HyperlinkSpan],
    row: u16,
    column: u16,
) -> Option<String> {
    let link = links
        .iter()
        .find(|link| link.row == row && column >= link.start_column && column <= link.end_column)
        .filter(|link| {
            screen_text_in_range(screen, row, link.start_column, link.end_column) == link.label
                && !link.label.trim().is_empty()
        })?;
    Some(link.url.clone())
}

fn sanitize_terminal_text(bytes: &[u8], max_chars: usize) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|character| !character.is_control())
        .take(max_chars)
        .collect()
}

fn decode_base64_text(input: &[u8]) -> Option<String> {
    if input.len() > 1_398_104 || input.len() % 4 != 0 {
        return None;
    }

    let mut decoded = Vec::with_capacity(input.len() / 4 * 3);
    for (index, chunk) in input.chunks_exact(4).enumerate() {
        let last_chunk = index + 1 == input.len() / 4;
        let values = [
            base64_value(chunk[0])?,
            base64_value(chunk[1])?,
            if chunk[2] == b'=' && last_chunk {
                0
            } else {
                base64_value(chunk[2])?
            },
            if chunk[3] == b'=' && last_chunk {
                0
            } else {
                base64_value(chunk[3])?
            },
        ];
        if (!last_chunk && (chunk[2] == b'=' || chunk[3] == b'='))
            || (chunk[2] == b'=' && chunk[3] != b'=')
        {
            return None;
        }
        decoded.push((values[0] << 2) | (values[1] >> 4));
        if chunk[2] != b'=' {
            decoded.push((values[1] << 4) | (values[2] >> 2));
        }
        if chunk[3] != b'=' {
            decoded.push((values[2] << 6) | values[3]);
        }
        if decoded.len() > 1024 * 1024 {
            return None;
        }
    }
    String::from_utf8(decoded).ok()
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn parse_file_uri(uri: &[u8]) -> Option<PathBuf> {
    let uri = std::str::from_utf8(uri).ok()?;
    let path = uri.strip_prefix("file://")?;
    let path = path.strip_prefix("localhost").unwrap_or(path);
    if !path.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(path)?;
    if decoded.chars().any(char::is_control) {
        return None;
    }

    #[cfg(windows)]
    let decoded = decoded
        .strip_prefix('/')
        .filter(|path| path.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(&decoded)
        .to_owned();

    Some(PathBuf::from(decoded))
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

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
    row: isize,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SearchMatch {
    scrollback: usize,
    row: u16,
    start_column: u16,
    end_column: u16,
}

#[derive(Default)]
struct SearchState {
    open: bool,
    autofocus: bool,
    query: String,
    searched_query: String,
    matches: Vec<SearchMatch>,
    selected: Option<usize>,
}

#[derive(Clone, Copy)]
struct ResizeDiagnostics {
    window_size: (f32, f32),
    canvas_size: (f32, f32),
    scale: f32,
    cell_size: (f32, f32),
    requested: (u16, u16),
    terminal: (u16, u16),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SpecialGlyph {
    Block {
        left: f32,
        top: f32,
        width: f32,
        height: f32,
    },
    HorizontalLine {
        thickness: f32,
    },
    DoubleHorizontalLine {
        thickness: f32,
    },
}

const CURSOR_SMEAR_FRAME_INTERVAL: Duration = Duration::from_millis(16);
const TERMINAL_RESIZE_DEBOUNCE: Duration = Duration::from_millis(100);
const TERMINAL_RIGHT_EDGE_INSET: f32 = 1.0;
const GLYPH_EDGE_OVERLAP: f32 = 0.75;

fn terminal_columns(canvas_width: f32, window_width: f32, cell_width: f32) -> usize {
    ((canvas_width.min(window_width) - TERMINAL_RIGHT_EDGE_INSET).max(0.0) / cell_width)
        .floor()
        .clamp(2.0, u16::MAX as f32) as usize
}

fn terminal_row_offset(
    viewport_rows: usize,
    screen: &vt100::Screen,
    shell_markers_seen: bool,
    at_shell_prompt: bool,
) -> usize {
    if !shell_markers_seen
        || !at_shell_prompt
        || screen.scrollback() > 0
        || screen.alternate_screen()
    {
        return 0;
    }

    let (screen_rows, screen_columns) = screen.size();
    let (cursor_row, _) = screen.cursor_position();
    let content_below_cursor = (cursor_row.saturating_add(1)..screen_rows).any(|row| {
        (0..screen_columns).any(|column| {
            screen
                .cell(row, column)
                .is_some_and(vt100::Cell::has_contents)
        })
    });

    if content_below_cursor {
        0
    } else {
        viewport_rows.saturating_sub(usize::from(cursor_row) + 1)
    }
}

fn terminal_resize_ready(
    current: (u16, u16),
    desired: (u16, u16),
    pending: &mut Option<(u16, u16, Instant)>,
    now: Instant,
) -> bool {
    if current == desired {
        *pending = None;
        return false;
    }

    match *pending {
        Some((rows, columns, started))
            if (rows, columns) == desired && now >= started + TERMINAL_RESIZE_DEBOUNCE =>
        {
            *pending = None;
            true
        }
        Some((rows, columns, _)) if (rows, columns) == desired => false,
        _ => {
            *pending = Some((desired.0, desired.1, now));
            false
        }
    }
}



fn bracketed_paste(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 12);
    bytes.extend_from_slice(b"\x1b[200~");
    bytes.extend_from_slice(text.as_bytes());
    bytes.extend_from_slice(b"\x1b[201~");
    bytes
}

fn sgr_mouse_report(
    button: u8,
    position: CellPosition,
    release: bool,
    motion: bool,
    modifiers: u8,
) -> Vec<u8> {
    let button = button | modifiers | if motion { 32 } else { 0 };
    format!(
        "\x1b[<{button};{};{}{}",
        position.column.saturating_add(1),
        position.row.saturating_add(1),
        if release { 'm' } else { 'M' },
    )
    .into_bytes()
}

fn wheel_mouse_reports(
    scroll: f32,
    cell_height: f32,
    remainder: &mut f32,
    position: CellPosition,
    modifiers: u8,
) -> Vec<Vec<u8>> {
    if !scroll.is_finite() || !cell_height.is_finite() || cell_height <= 0.0 {
        return Vec::new();
    }
    let total = *remainder + scroll;
    let steps = (total / cell_height).trunc().clamp(-32.0, 32.0) as i32;
    *remainder = total - steps as f32 * cell_height;
    (0..steps.unsigned_abs())
        .map(|_| {
            sgr_mouse_report(
                if steps > 0 { 65 } else { 64 },
                position,
                false,
                false,
                modifiers,
            )
        })
        .collect()
}


fn special_glyph(glyph: &str) -> Option<SpecialGlyph> {
    let block = |left, top, width, height| {
        Some(SpecialGlyph::Block {
            left,
            top,
            width,
            height,
        })
    };

    match glyph {
        "█" => block(0.0, 0.0, 1.0, 1.0),
        "▉" => block(0.0, 0.0, 0.875, 1.0),
        "▊" => block(0.0, 0.0, 0.75, 1.0),
        "▋" => block(0.0, 0.0, 0.625, 1.0),
        "▌" => block(0.0, 0.0, 0.5, 1.0),
        "▍" => block(0.0, 0.0, 0.375, 1.0),
        "▎" => block(0.0, 0.0, 0.25, 1.0),
        "▏" => block(0.0, 0.0, 0.125, 1.0),
        "▐" => block(0.5, 0.0, 0.5, 1.0),
        "▀" => block(0.0, 0.0, 1.0, 0.5),
        "▄" => block(0.0, 0.5, 1.0, 0.5),
        "▔" => block(0.0, 0.0, 1.0, 0.125),
        "▁" => block(0.0, 0.875, 1.0, 0.125),
        "▂" => block(0.0, 0.75, 1.0, 0.25),
        "▃" => block(0.0, 0.625, 1.0, 0.375),
        "▅" => block(0.0, 0.375, 1.0, 0.625),
        "▆" => block(0.0, 0.25, 1.0, 0.75),
        "▇" => block(0.0, 0.125, 1.0, 0.875),
        "-" => Some(SpecialGlyph::HorizontalLine { thickness: 0.04 }),
        "─" => Some(SpecialGlyph::HorizontalLine { thickness: 0.08 }),
        "━" => Some(SpecialGlyph::HorizontalLine { thickness: 0.2 }),
        "=" | "═" => Some(SpecialGlyph::DoubleHorizontalLine { thickness: 0.08 }),
        _ => None,
    }
}

fn special_glyph_at(cell: &vt100::Cell) -> Option<SpecialGlyph> {
    if cell.is_wide_continuation() {
        None
    } else {
        special_glyph(cell.contents())
    }
}

fn joined_glyph_rect(rect: Rect) -> Rect {
    Rect::new(
        rect.x - GLYPH_EDGE_OVERLAP,
        rect.y - GLYPH_EDGE_OVERLAP,
        rect.w + GLYPH_EDGE_OVERLAP * 2.0,
        rect.h + GLYPH_EDGE_OVERLAP * 2.0,
    )
}

fn joined_horizontal_line_rect(rect: Rect) -> Rect {
    Rect::new(
        rect.x - GLYPH_EDGE_OVERLAP,
        rect.y,
        rect.w + GLYPH_EDGE_OVERLAP * 2.0,
        rect.h,
    )
}

fn special_glyph_color(
    cell: &vt100::Cell,
    colors: TerminalColors,
) -> Color {
    let color = colors.from_terminal_color(
        if cell.inverse() {
            cell.bgcolor()
        } else {
            cell.fgcolor()
        },
        colors.foreground,
    );
    if cell.dim() {
        Color {
            r: color.r * 0.65,
            g: color.g * 0.65,
            b: color.b * 0.65,
            a: color.a,
        }
    } else {
        color
    }
}

fn glyph_fills_cell_width(glyph: SpecialGlyph) -> bool {
    match glyph {
        SpecialGlyph::Block { left, width, .. } => left == 0.0 && width == 1.0,
        SpecialGlyph::HorizontalLine { .. } | SpecialGlyph::DoubleHorizontalLine { .. } => true,
    }
}

#[cfg(windows)]
fn draw_windows_tilde(
    painter: &mut cpui::Painter<'_>,
    x: f32,
    y: f32,
    cell_width: f32,
    cell_height: f32,
    color: Color,
) {
    const CENTERS: [f32; 11] = [
        0.50, 0.54, 0.58, 0.56, 0.51, 0.45, 0.41, 0.40, 0.44, 0.49, 0.51,
    ];
    let width = cell_width * 0.12;
    let step = cell_width * 0.082;
    let thickness = (cell_height * 0.07).max(1.0);
    for (index, center) in CENTERS.into_iter().enumerate() {
        painter.rect(
            Rect::new(
                x + cell_width * 0.06 + index as f32 * step,
                y + cell_height * center - thickness / 2.0,
                width,
                thickness,
            ),
            color,
        );
    }
}

#[cfg(windows)]
fn windows_shift_backtick_just_pressed(shift: bool, was_down: &mut bool) -> bool {
    let key_down =
        unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0xC0) < 0 };
    let pressed = shift && key_down && !*was_down;
    *was_down = key_down;
    pressed
}

#[cfg(any(windows, test))]
fn append_tilde_if_missing(text: &mut String, key_pressed: bool) {
    if key_pressed && !text.contains('~') {
        text.push('~');
    }
}

fn search_scrollback<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    query: &str,
) -> Vec<SearchMatch> {
    let query = query
        .chars()
        .flat_map(char::to_lowercase)
        .collect::<Vec<_>>();
    if query.is_empty() {
        return Vec::new();
    }

    let (rows, columns) = parser.screen().size();
    let previous_scrollback = parser.screen().scrollback();
    parser.screen_mut().set_scrollback(usize::MAX);
    let mut scrollback = parser.screen().scrollback();
    let mut matches = Vec::new();
    let mut seen = std::collections::HashSet::new();

    loop {
        parser.screen_mut().set_scrollback(scrollback);
        let screen = parser.screen();
        for row in 0..rows {
            let mut characters = Vec::new();
            for column in 0..columns {
                let Some(cell) = screen.cell(row, column) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                if cell.has_contents() {
                    for character in cell.contents().chars() {
                        for folded in character.to_lowercase() {
                            characters.push((folded, column));
                        }
                    }
                } else {
                    characters.push((' ', column));
                }
            }

            if characters.len() < query.len() {
                continue;
            }
            for start in 0..=characters.len().saturating_sub(query.len()) {
                let end = start + query.len();
                if characters[start..end]
                    .iter()
                    .map(|(character, _)| *character)
                    .eq(query.iter().copied())
                {
                    let line_position = row as isize - scrollback as isize;
                    let range = (
                        line_position,
                        characters[start].1,
                        characters[end - 1].1.saturating_add(1),
                    );
                    if !seen.insert(range) {
                        continue;
                    }
                    matches.push(SearchMatch {
                        scrollback,
                        row,
                        start_column: characters[start].1,
                        end_column: characters[end - 1].1.saturating_add(1),
                    });
                }
            }
        }

        if scrollback == 0 {
            break;
        }
        scrollback = scrollback.saturating_sub(usize::from(rows).max(1));
    }

    parser.screen_mut().set_scrollback(previous_scrollback);
    matches
}

fn url_at(screen: &vt100::Screen, row: u16, column: u16) -> Option<String> {
    urls_in_row(screen, row)
        .into_iter()
        .find(|(start, end, _)| column >= *start && column <= *end)
        .map(|(_, _, url)| url)
}

fn urls_in_row(screen: &vt100::Screen, row: u16) -> Vec<(u16, u16, String)> {
    let (_, columns) = screen.size();
    let mut characters = Vec::new();
    for current_column in 0..columns {
        let Some(cell) = screen.cell(row, current_column) else {
            return Vec::new();
        };
        if cell.is_wide_continuation() {
            continue;
        }
        if cell.has_contents() {
            characters.extend(
                cell.contents()
                    .chars()
                    .map(|character| (character, current_column)),
            );
        } else {
            characters.push((' ', current_column));
        }
    }

    let mut index = 0;
    let mut urls = Vec::new();
    while index < characters.len() {
        while index < characters.len() && characters[index].0.is_whitespace() {
            index += 1;
        }
        let start = index;
        while index < characters.len() && !characters[index].0.is_whitespace() {
            index += 1;
        }
        if start == index {
            continue;
        }

        let token = characters[start..index]
            .iter()
            .map(|(character, _)| *character)
            .collect::<String>();
        let Some(url_start) = token
            .find("https://")
            .or_else(|| token.find("http://"))
        else {
            continue;
        };
        let candidate = token[url_start..].trim_end_matches(|character: char| {
            matches!(character, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\'' | '"')
        });
        if candidate.is_empty() {
            continue;
        }
        let start_index = start + token[..url_start].chars().count();
        let end_index = start_index + candidate.chars().count() - 1;
        let start_cell = characters[start_index].1;
        let end_cell = characters[end_index].1;
        if valid_http_url(candidate) {
            urls.push((start_cell, end_cell, candidate.to_owned()));
        }
    }
    urls
}

fn valid_http_url(url: &str) -> bool {
    if url
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
        || url.contains('\\')
    {
        return false;
    }
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .and_then(|host_and_path| host_and_path.split(['/', '?', '#']).next())
        .is_some_and(|authority| !authority.is_empty())
}

fn open_url(url: &str) -> Result<()> {
    if !valid_http_url(url) {
        anyhow::bail!("only valid HTTP and HTTPS URLs can be opened");
    }

    #[cfg(any(windows, target_os = "linux"))]
    {
        #[cfg(windows)]
        let mut command = Command::new("explorer.exe");
        #[cfg(target_os = "linux")]
        let mut command = Command::new("xdg-open");
        command
            .arg(url)
            .spawn()
            .context("starting the default browser")?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    anyhow::bail!("URL opening is only supported on Windows and Linux")
}

impl CellSelection {
    fn bounds(self) -> (CellPosition, CellPosition) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

fn clear_terminal_scrollback<CB: vt100::Callbacks + Clone>(
    parser: &mut vt100::Parser<CB>,
    scrollback: usize,
) {
    parser.screen_mut().set_scrollback(0);
    let (rows, columns) = parser.screen().size();
    let state = parser.screen().state_formatted();
    let callbacks = parser.callbacks().clone();
    let mut cleared = vt100::Parser::new_with_callbacks(rows, columns, scrollback, callbacks);
    cleared.process(&state);
    *parser = cleared;
}

fn preserve_scrolled_off_rows<CB: vt100::Callbacks>(parser: &mut vt100::Parser<CB>, rows: u16) {
    let (current_rows, _) = parser.screen().size();
    let (cursor_row, _) = parser.screen().cursor_position();
    let rows_to_scroll = current_rows.saturating_sub(rows).min(cursor_row);
    if rows_to_scroll > 0 && !parser.screen().alternate_screen() {
        let scroll = format!("\x1b[{rows_to_scroll}S\x1b[{rows_to_scroll}A");
        parser.process(scroll.as_bytes());
    }
}

#[derive(Clone, Copy)]
struct TerminalGeometry {
    rect: Rect,
    cell_width: f32,
    cell_height: f32,
    rows: usize,
    columns: usize,
    row_offset: usize,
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
        let row = ((pointer.1 - self.rect.y) / self.cell_height).floor() as isize
            - self.row_offset as isize;
        if !clamp && (row < 0 || row >= self.rows as isize) {
            return None;
        }
        Some(CellPosition {
            row: row.clamp(0, self.rows.saturating_sub(1) as isize),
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
    ClearScrollback,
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
                } else if sequence == b"\x1b[3J" {
                    Some(DsrRequest::ClearScrollback)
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
    parser: vt100::Parser<TerminalCallbacks>,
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
    pending_resize: Option<(u16, u16, Instant)>,
    resize_diagnostics: Option<ResizeDiagnostics>,
    last_mouse_position: Option<CellPosition>,
    mouse_wheel_remainder: f32,
    selection: Option<CellSelection>,
    selecting: bool,
    scroll_remainder: f32,
    cursor_trail: VecDeque<CursorTrail>,
    search: SearchState,
    native_backdrop: NativeBackdrop,
    #[cfg(windows)]
    window_bounds_diagnostics: Option<crate::backdrop::WindowBoundsDiagnostics>,
    #[cfg(windows)]
    shift_backtick_down: bool,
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
        if let Some(working_directory) = &config.working_directory {
            command.cwd(working_directory);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "bubbletty");
        for (key, value) in &config.env {
            command.env(key, value);
        }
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

        let parser = vt100::Parser::new_with_callbacks(
            24,
            80,
            config.scrollback,
            TerminalCallbacks {
                allow_osc52_clipboard: config.allow_osc52_clipboard,
                ..TerminalCallbacks::default()
            },
        );
        Ok(Self {
            parser,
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
            pending_resize: None,
            resize_diagnostics: None,
            last_mouse_position: None,
            mouse_wheel_remainder: 0.0,
            selection: None,
            selecting: false,
            scroll_remainder: 0.0,
            cursor_trail: VecDeque::new(),
            search: SearchState::default(),
            native_backdrop: NativeBackdrop::default(),
            #[cfg(windows)]
            window_bounds_diagnostics: None,
            #[cfg(windows)]
            shift_backtick_down: false,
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
                preserve_scrolled_off_rows(&mut self.parser, rows);
                self.parser.screen_mut().set_size(rows, cols);
                self.parser.callbacks_mut().hyperlinks.clear();
                self.parser.callbacks_mut().active_hyperlink = None;
                self.dimensions = (rows, cols);
                true
            }
            Err(error) => {
                self.status = Some(format!("PTY resize failed: {error}"));
                false
            }
        }
    }

    fn clear_scrollback(&mut self) {
        clear_terminal_scrollback(&mut self.parser, self.config.scrollback);
        self.selection = None;
        self.selecting = false;
        self.scroll_remainder = 0.0;
        self.cursor_trail.clear();
    }

    fn refresh_search(&mut self) {
        if self.search.query == self.search.searched_query {
            return;
        }

        self.search.searched_query.clone_from(&self.search.query);
        self.search.matches = search_scrollback(&mut self.parser, &self.search.query);
        self.search.selected = (!self.search.matches.is_empty()).then_some(0);
        if let Some(selected) = self.search.selected {
            self.parser
                .screen_mut()
                .set_scrollback(self.search.matches[selected].scrollback);
            self.scroll_remainder = 0.0;
        }
    }

    fn navigate_search(&mut self, backwards: bool) {
        if self.search.matches.is_empty() {
            return;
        }
        let selected = self.search.selected.unwrap_or(0);
        let next = if backwards {
            if selected == 0 {
                self.search.matches.len() - 1
            } else {
                selected - 1
            }
        } else {
            (selected + 1) % self.search.matches.len()
        };
        self.search.selected = Some(next);
        self.parser
            .screen_mut()
            .set_scrollback(self.search.matches[next].scrollback);
        self.scroll_remainder = 0.0;
    }

    fn render_terminal(&mut self, ui: &mut Ui<'_>) -> cpui::Response {
        let font_size = self.config.font_size;
        let font = Font::mono(font_size);
        let parser = &self.parser;
        let colors = self.colors;
        let selection = self.selection;
        let active_search_match = self
            .search
            .selected
            .and_then(|selected| self.search.matches.get(selected).copied());
        let show_cursor = parser.screen().scrollback() == 0;
        let now = Instant::now();
        let smear_enabled = self.config.theme.cursor_smear;
        let smear_duration = Duration::from_millis(self.config.theme.cursor_smear_duration_ms);
        if smear_enabled && show_cursor {
            self.cursor_trail
                .retain(|trail| now.duration_since(trail.moved_at) < smear_duration);
        } else {
            self.cursor_trail.clear();
        }
        let cursor_trail = &self.cursor_trail;
        let active_smear = !cursor_trail.is_empty();
        let mut resized = None;
        let mut geometry = None;
        let mut canvas_size = None;
        let mut cell_size = None;
        let window_size = ui.window_size();
        let scale = ui.scale_factor();
        let window_width = window_size.0;
        #[cfg(windows)]
        let window_width = self
            .window_bounds_diagnostics
            .and_then(|bounds| bounds.usable_client_width)
            .map_or(window_width, |usable_width| {
                usable_width as f32 / scale
            });

        let response = ui
            .canvas(Sizing::FILL, Sizing::FILL)
            .track_pointer()
            .paint(|p| {
                let (width, height) = p.size();
                let cell_width = p.measure(font, "0").max(1.0);
                let cell_height = font_size * 1.45;
                canvas_size = Some((width, height));
                cell_size = Some((cell_width, cell_height));
                let columns = terminal_columns(width, window_width, cell_width);
                let rows =
                    ((height / cell_height).floor() as usize).clamp(1, u16::MAX as usize);
                resized = Some((rows as u16, columns as u16));

                p.rect(Rect::new(0.0, 0.0, width, height), colors.background);

                let screen = parser.screen();
                let (screen_rows, screen_columns) = screen.size();
                let visible_rows = rows.min(screen_rows as usize);
                let visible_columns = columns.min(screen_columns as usize);
                let callbacks = parser.callbacks();
                let row_offset = terminal_row_offset(
                    rows,
                    screen,
                    callbacks.shell_markers_seen,
                    callbacks.at_shell_prompt,
                );
                let drawn_rows = visible_rows.min(rows.saturating_sub(row_offset));
                geometry = Some((
                    cell_width,
                    cell_height,
                    visible_rows,
                    visible_columns,
                    row_offset,
                ));

                for row in 0..drawn_rows {
                    draw_row_backgrounds(
                        p,
                        screen,
                        row as u16,
                        visible_columns as u16,
                        cell_width,
                        cell_height,
                        row_offset,
                        colors,
                    );
                }

                if let Some(found) = active_search_match
                    && found.scrollback == parser.screen().scrollback()
                {
                    draw_search_match(
                        p,
                        found,
                        rows,
                        visible_columns,
                        cell_width,
                        cell_height,
                        row_offset,
                    );
                }

                if let Some(selection) = selection {
                    draw_selection(
                        p,
                        selection,
                        rows,
                        visible_columns,
                        cell_width,
                        cell_height,
                        colors.foreground,
                        parser.screen().scrollback(),
                        row_offset,
                    );
                }

                for row in 0..drawn_rows {
                    draw_row(
                        p,
                        screen,
                        row as u16,
                        visible_columns as u16,
                        cell_width,
                        cell_height,
                        font,
                        colors,
                        row_offset,
                        &callbacks.hyperlinks,
                    );
                }

                let cursor = screen.cursor_position();
                if show_cursor && !screen.hide_cursor() {
                    let (row, column) = cursor;
                    if usize::from(row) < drawn_rows && usize::from(column) < visible_columns {
                        let x = f32::from(column) * cell_width;
                        let y = (f32::from(row) + row_offset as f32) * cell_height;
                        for trail in cursor_trail {
                            let (trail_row, trail_column) = trail.position;
                            if usize::from(trail_row) >= drawn_rows
                                || usize::from(trail_column) >= visible_columns
                            {
                                continue;
                            }
                            let age = now.duration_since(trail.moved_at);
                            let opacity = 0.4
                                * (1.0 - age.as_secs_f32() / smear_duration.as_secs_f32());
                            p.rect(
                                Rect::new(
                                    f32::from(trail_column) * cell_width,
                                    (f32::from(trail_row) + row_offset as f32) * cell_height,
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

        let mut clicked_url = None;
        if let Some((cell_width, cell_height, rows, columns, row_offset)) = geometry
            && rows > 0
            && columns > 0
        {
            let geometry = TerminalGeometry {
                rect: response.rect(),
                cell_width,
                cell_height,
                rows,
                columns,
                row_offset,
            };
            let (
                pressed,
                down,
                released,
                pointer,
                scroll,
                command_held,
                secondary,
                middle_pressed,
                middle_down,
                middle_released,
                shift_held,
            ) = {
                let input = ui.input();
                (
                    input.pressed,
                    input.down,
                    input.released,
                    input.pointer,
                    input.scroll,
                    input.command,
                    input.secondary,
                    input.middle_pressed,
                    input.middle_down,
                    input.middle_released,
                    input.shift,
                )
            };
            let (mouse_mode, mouse_encoding) = {
                let screen = self.parser.screen();
                (
                    screen.mouse_protocol_mode(),
                    screen.mouse_protocol_encoding(),
                )
            };
            let mouse_reporting = mouse_encoding == vt100::MouseProtocolEncoding::Sgr
                && mouse_mode != vt100::MouseProtocolMode::None
                && !shift_held;

            if pressed && response.hovered() && command_held {
                if let Some(position) = pointer.and_then(|at| geometry.cell_at(at, false)) {
                    clicked_url = (self.parser.screen().scrollback() == 0)
                        .then(|| {
                            hyperlink_at(
                                self.parser.screen(),
                                &self.parser.callbacks().hyperlinks,
                                position.row as u16,
                                position.column,
                            )
                        })
                        .flatten()
                        .or_else(|| {
                            url_at(self.parser.screen(), position.row as u16, position.column)
                        });
                }
            } else if !mouse_reporting
                && pressed
                && response.hovered()
                && let Some(position) = pointer.and_then(|at| geometry.cell_at(at, false))
            {
                self.selection = Some(CellSelection {
                    anchor: CellPosition {
                        row: position.row - self.parser.screen().scrollback() as isize,
                        ..position
                    },
                    focus: CellPosition {
                        row: position.row - self.parser.screen().scrollback() as isize,
                        ..position
                    },
                });
                self.selecting = true;
            }
            if mouse_reporting && response.hovered() {
                let position = pointer
                    .and_then(|at| geometry.cell_at(at, true))
                    .or(self.last_mouse_position);
                if let Some(position) = position {
                    let modifiers = u8::from(shift_held) * 4 + u8::from(command_held) * 16;
                    let mut reports = Vec::new();
                    if pressed {
                        reports.extend(sgr_mouse_report(0, position, false, false, modifiers));
                        self.selecting = false;
                    }
                    if released && mouse_mode != vt100::MouseProtocolMode::Press {
                        reports.extend(sgr_mouse_report(0, position, true, false, modifiers));
                    }
                    if middle_pressed {
                        reports.extend(sgr_mouse_report(1, position, false, false, modifiers));
                        self.selecting = false;
                    }
                    if middle_released && mouse_mode != vt100::MouseProtocolMode::Press {
                        reports.extend(sgr_mouse_report(1, position, true, false, modifiers));
                    }
                    if secondary {
                        reports.extend(sgr_mouse_report(2, position, false, false, modifiers));
                        if mouse_mode != vt100::MouseProtocolMode::Press {
                            reports.extend(sgr_mouse_report(2, position, true, false, modifiers));
                        }
                        self.selecting = false;
                    }

                    let moved = self.last_mouse_position != Some(position);
                    if moved {
                        match mouse_mode {
                            vt100::MouseProtocolMode::ButtonMotion if down || middle_down => {
                                reports.extend(sgr_mouse_report(
                                    if middle_down { 1 } else { 0 },
                                    position,
                                    false,
                                    true,
                                    modifiers,
                                ));
                            }
                            vt100::MouseProtocolMode::AnyMotion => {
                                reports
                                    .extend(sgr_mouse_report(3, position, false, true, modifiers));
                            }
                            _ => {}
                        }
                        self.last_mouse_position = Some(position);
                    }
                    if scroll != 0.0 {
                        for report in wheel_mouse_reports(
                            scroll,
                            cell_height,
                            &mut self.mouse_wheel_remainder,
                            position,
                            modifiers,
                        ) {
                            reports.extend(report);
                        }
                    }
                    self.send(&reports);
                }
            }
            if response.hovered() && !mouse_reporting {
                let rows = scrollback_rows(-scroll, cell_height, &mut self.scroll_remainder);
                if rows != 0 {
                    let current = self.parser.screen().scrollback() as isize;
                    let target = current.saturating_add(rows).max(0) as usize;
                    self.parser.screen_mut().set_scrollback(target);
                    if self.parser.screen().scrollback() != current as usize {
                        ui.request_repaint();
                    } else {
                        self.scroll_remainder = 0.0;
                    }
                }
            }
            if self.selecting {
                if let Some(pointer) = pointer {
                    if let Some(mut selection) = self.selection {
                        if let Some(position) = geometry.cell_at(pointer, true) {
                            selection.focus = CellPosition {
                                row: position.row - self.parser.screen().scrollback() as isize,
                                ..position
                            };
                        }
                        self.selection = Some(selection);
                    }
                }
                if released || !down {
                    self.selecting = false;
                }
            }
            if pressed || down || released {
                ui.request_repaint();
            }
        }

        if let Some((rows, columns)) = resized {
            if terminal_resize_ready(
                self.dimensions,
                (rows, columns),
                &mut self.pending_resize,
                Instant::now(),
            ) {
                if self.resize(rows, columns) {
                    ui.request_repaint();
                }
            } else if let Some((_, _, started)) = self.pending_resize {
                let deadline = started + TERMINAL_RESIZE_DEBOUNCE;
                ui.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
            }
        }

        if self.debug
            && let (Some(canvas_size), Some(cell_size), Some(requested)) =
                (canvas_size, cell_size, resized)
        {
            self.resize_diagnostics = Some(ResizeDiagnostics {
                window_size,
                canvas_size,
                scale,
                cell_size,
                requested,
                terminal: self.dimensions,
            });
        }

        if let Some(url) = clicked_url
            && let Err(error) = open_url(&url)
        {
            self.status = Some(format!("Could not open URL: {error:#}"));
        }

        response
    }

    fn handle_input(&mut self, ui: &mut Ui<'_>) {
        let open_search = Shortcut::new('f').ctrl().shift();
        if !self.search.open && ui.shortcut_pressed(open_search) {
            self.search.open = true;
            self.search.autofocus = true;
            self.search.query.clear();
            self.search.searched_query.clear();
            self.search.matches.clear();
            self.search.selected = None;
            return;
        }
        if self.search.open {
            if ui.key_pressed(Key::Escape) {
                self.search.open = false;
                return;
            }
            if ui.shortcut_pressed(Shortcut::new(Key::F3).shift())
                || ui.shortcut_pressed(Shortcut::new(Key::Enter).shift())
            {
                self.navigate_search(true);
                return;
            }
            if ui.key_pressed(Key::F3) || ui.key_pressed(Key::Enter) {
                self.navigate_search(false);
                return;
            }
            return;
        }

        let copy_shortcut = Shortcut::new('c').ctrl().shift();
        let copy_selection = ui.shortcut_pressed(copy_shortcut);
        if copy_selection && let Some(selection) = self.selection {
            let text = selection_text(&mut self.parser, selection);
            if !text.is_empty() {
                ui.copy_text(text);
            }
        }

        let bracketed_paste_requested = ui.shortcut_pressed(Shortcut::command('v'))
            || ui.shortcut_pressed(Shortcut::new(Key::Insert).shift());
        let text = ui.input().text.clone();
        #[cfg(windows)]
        let text = {
            let mut text = text;
            let shift = ui.input().shift;
            let key_pressed =
                windows_shift_backtick_just_pressed(shift, &mut self.shift_backtick_down);
            append_tilde_if_missing(&mut text, key_pressed);
            text
        };
        if (ui.key_pressed(Key::Enter) || text.contains('\n') || text.contains('\r'))
            && self.parser.callbacks().shell_markers_seen
        {
            self.parser.callbacks_mut().at_shell_prompt = false;
        }
        if !text.is_empty() && bracketed_paste_requested && self.parser.screen().bracketed_paste() {
            let pasted = bracketed_paste(&text);
            self.send(&pasted);
        } else {
            self.send(text.as_bytes());
        }
        let mut sent_input = !text.is_empty();
        let screen = self.parser.screen();
        let application_cursor = screen.application_cursor();
        let keys = [
            (Key::Enter, "enter", b"\r".as_slice()),
            (Key::Backspace, "backspace", b"\x7f"),
            (Key::Delete, "delete", b"\x1b[3~"),
            (Key::Insert, "insert", b"\x1b[2~"),
            (Key::Tab, "tab", b"\t"),
            (Key::Escape, "escape", b"\x1b"),
            (Key::Up, "up", if application_cursor { b"\x1bOA" } else { b"\x1b[A" }),
            (Key::Down, "down", if application_cursor { b"\x1bOB" } else { b"\x1b[B" }),
            (Key::Right, "right", if application_cursor { b"\x1bOC" } else { b"\x1b[C" }),
            (Key::Left, "left", if application_cursor { b"\x1bOD" } else { b"\x1b[D" }),
            (Key::WordRight, "ctrl+right", b"\x1b[1;5C"),
            (Key::WordLeft, "ctrl+left", b"\x1b[1;5D"),
            (Key::Home, "home", b"\x1b[H"),
            (Key::End, "end", b"\x1b[F"),
            (Key::PageUp, "page_up", b"\x1b[5~"),
            (Key::PageDown, "page_down", b"\x1b[6~"),
            (Key::Copy, "ctrl+c", b"\x03"),
            (Key::Cut, "ctrl+x", b"\x18"),
            (Key::Undo, "ctrl+z", b"\x1a"),
            (Key::Redo, "ctrl+y", b"\x1a"),
            (Key::SelectAll, "ctrl+a", b"\x01"),
            (Key::F1, "f1", b"\x1bOP"),
            (Key::F2, "f2", b"\x1bOQ"),
            (Key::F3, "f3", b"\x1bOR"),
            (Key::F4, "f4", b"\x1bOS"),
            (Key::F5, "f5", b"\x1b[15~"),
            (Key::F6, "f6", b"\x1b[17~"),
            (Key::F7, "f7", b"\x1b[18~"),
            (Key::F8, "f8", b"\x1b[19~"),
            (Key::F9, "f9", b"\x1b[20~"),
            (Key::F10, "f10", b"\x1b[21~"),
            (Key::F11, "f11", b"\x1b[23~"),
            (Key::F12, "f12", b"\x1b[24~"),
        ];
        for (key, name, default_sequence) in keys {
            if key == Key::Copy && copy_selection {
                continue;
            }
            if key == Key::Insert && bracketed_paste_requested {
                continue;
            }
            if ui.key_pressed(key) {
                sent_input = true;
                let sequence = self
                    .config
                    .keybindings
                    .get(name)
                    .map_or_else(|| default_sequence.to_vec(), |value| value.as_bytes().to_vec());
                self.send(&sequence);
            }
        }

        for (letter, control) in ('a'..='z').zip(1_u8..=26) {
            if matches!(letter, 'a' | 'c' | 'v' | 'x' | 'y' | 'z') {
                continue;
            }
            if ui.shortcut_pressed(Shortcut::new(letter).ctrl()) {
                sent_input = true;
                let chord = format!("ctrl+{letter}");
                let sequence = self
                    .config
                    .keybindings
                    .get(&chord)
                    .map_or_else(|| vec![control], |value| value.as_bytes().to_vec());
                self.send(&sequence);
            }
        }
        if sent_input {
            self.parser.screen_mut().set_scrollback(0);
            self.scroll_remainder = 0.0;
            self.selection = None;
            ui.request_repaint();
        }
    }
}

impl App for TerminalApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let callbacks = self.parser.callbacks();
        let mut title = callbacks
            .window_title
            .clone()
            .unwrap_or_else(|| "bubbletty".to_owned());
        if let Some(current_directory) = &callbacks.current_directory {
            title.push_str(" - ");
            title.push_str(&current_directory.display().to_string());
        }
        ui.set_title(title);
        if let Some(text) = self.parser.callbacks_mut().pending_clipboard_text.take() {
            ui.copy_text(text);
        }


        #[cfg(windows)]
        match crate::backdrop::window_bounds_diagnostics(ui) {
            Ok(diagnostics) => {
                self.window_bounds_diagnostics = Some(diagnostics);
            }
            Err(error) => self.status = Some(format!("Window bounds inspection failed: {error:#}")),
        }

        match self
            .native_backdrop
            .update(ui, self.config.theme.background_blur)
        {
            Ok(Some(true)) => {
                if self
                    .status
                    .as_deref()
                    .is_some_and(|message| message.starts_with("Background blur"))
                {
                    self.status = None;
                }
            }
            Ok(Some(false)) => {
                self.status = Some(
                    "Background blur is unavailable with this window system or compositor"
                        .into(),
                );
            }
            Ok(None) => {}
            Err(error) => self.status = Some(format!("Background blur failed: {error:#}")),
        }

        if !self.search.open {
            ui.clear_focus();
        }
        let mut drag_bar_background = self.colors.background;
        drag_bar_background.a = drag_bar_background.a.max(0.01);

        #[cfg(windows)]
        let window_insets = self
            .window_bounds_diagnostics
            .map_or(cpui::Edges::default(), |bounds| {
                crate::backdrop::maximized_content_insets(
                    bounds.cpui_maximized || bounds.native_maximized,
                    bounds.client_origin,
                    bounds.client_size,
                    bounds.work_area,
                    ui.scale_factor(),
                )
            });
        #[cfg(not(windows))]
        let window_insets = cpui::Edges::default();

        ui.column().fill().padding(window_insets).children(|ui| {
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
                if self.search.open {
                    let input = ui
                        .text_input(&mut self.search.query)
                        .placeholder("Search scrollback (Enter: next, Esc: close)");
                    if self.search.autofocus {
                        input.autofocus();
                        self.search.autofocus = false;
                    } else {
                        drop(input);
                    }
                    self.refresh_search();
                    if !self.search.query.is_empty() {
                        let result = self.search.selected.map_or_else(
                            || format!("No matches for {:?}", self.search.query),
                            |selected| format!("Match {} of {}", selected + 1, self.search.matches.len()),
                        );
                        ui.text(result).text_sm().muted();
                    }
                }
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
                if self.debug {
                    let callbacks = self.parser.callbacks();
                    let prompt_state = if !callbacks.shell_markers_seen {
                        "not detected"
                    } else if callbacks.at_shell_prompt {
                        "active"
                    } else {
                        "inactive"
                    };
                    let row_offset = terminal_row_offset(
                        usize::from(self.dimensions.0),
                        self.parser.screen(),
                        callbacks.shell_markers_seen,
                        callbacks.at_shell_prompt,
                    );
                    ui.text(format!(
                        "Shell integration: {prompt_state}; prompt row offset {row_offset}"
                    ))
                    .text_sm()
                    .muted();
                }

                if self.debug
                    && let Some(diagnostics) = self.resize_diagnostics
                {
                    ui.text(format!(
                        "Resize window {:.1}x{:.1} dp (~{:.0}x{:.0} px @ {:.2}); canvas {:.1}x{:.1} dp",
                        diagnostics.window_size.0,
                        diagnostics.window_size.1,
                        diagnostics.window_size.0 * diagnostics.scale,
                        diagnostics.window_size.1 * diagnostics.scale,
                        diagnostics.scale,
                        diagnostics.canvas_size.0,
                        diagnostics.canvas_size.1,
                    ))
                    .text_sm()
                    .muted();
                    ui.text(format!(
                        "Cell {:.2}x{:.2} dp ({:.2} px wide); PTY {}x{} -> {}x{}",
                        diagnostics.cell_size.0,
                        diagnostics.cell_size.1,
                        diagnostics.cell_size.0 * diagnostics.scale,
                        diagnostics.terminal.1,
                        diagnostics.terminal.0,
                        diagnostics.requested.1,
                        diagnostics.requested.0,
                    ))
                    .text_sm()
                    .muted();
                }
                #[cfg(windows)]
                if self.debug
                    && let Some(bounds) = self.window_bounds_diagnostics
                {
                    ui.text(format!(
                        "Maximized CPUI={} Win32={}; window ({},{}) {}x{}, client ({},{}) {}x{}, usable width={:?} px; work area ({},{}) {}x{}",
                        bounds.cpui_maximized,
                        bounds.native_maximized,
                        bounds.current.0,
                        bounds.current.1,
                        bounds.current.2 - bounds.current.0,
                        bounds.current.3 - bounds.current.1,
                        bounds.client_origin.0,
                        bounds.client_origin.1,
                        bounds.client_size.0,
                        bounds.client_size.1,
                        bounds.usable_client_width,
                        bounds.work_area.0,
                        bounds.work_area.1,
                        bounds.work_area.2 - bounds.work_area.0,
                        bounds.work_area.3 - bounds.work_area.1,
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

        if self.debug {
        }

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
                    if requests.contains(&DsrRequest::ClearScrollback) {
                        self.clear_scrollback();
                    }
                    for request in requests {
                        match request {
                            DsrRequest::Status => self.send(b"\x1b[0n"),
                            DsrRequest::CursorPosition => {
                                let (row, column) = self.parser.screen().cursor_position();
                                let response = format!("\x1b[{};{}R", row + 1, column + 1);
                                self.send(response.as_bytes());
                            }
                            DsrRequest::ClearScrollback => {}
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
                            self.parser.callbacks_mut().allow_osc52_clipboard = config.allow_osc52_clipboard;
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
        .name("bubbletty-pty-reader".into())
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
        .name("bubbletty-child-monitor".into())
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
        .name("bubbletty-config-monitor".into())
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
    scrollback: usize,
    row_offset: usize,
) {
    if rows == 0 || columns == 0 {
        return;
    }
    let (start, end) = selection.bounds();
    let start_row = start
        .row
        .saturating_add(scrollback as isize)
        .saturating_add(row_offset as isize);
    let end_row = end
        .row
        .saturating_add(scrollback as isize)
        .saturating_add(row_offset as isize);
    if end_row < 0 || start_row >= rows as isize {
        return;
    }
    let first_row = start_row.max(0) as usize;
    let last_row = end_row.min((rows - 1) as isize) as usize;
    let start_column = usize::from(start.column).min(columns - 1);
    for row in first_row..=last_row {
        let first_column = if row as isize == start_row {
            start_column
        } else {
            0
        };
        let final_column = if row as isize == end_row {
            usize::from(end.column.min((columns - 1) as u16)).saturating_add(1)
        } else {
            columns
        }
        .min(columns);
        if first_column >= final_column {
            continue;
        }
        painter.rect(
            Rect::new(
                first_column as f32 * cell_width,
                row as f32 * cell_height,
                (final_column - first_column) as f32 * cell_width,
                cell_height,
            ),
            color.alpha(0.3),
        );
    }
}

fn draw_search_match(
    painter: &mut cpui::Painter<'_>,
    found: SearchMatch,
    visible_rows: usize,
    visible_columns: usize,
    cell_width: f32,
    cell_height: f32,
    row_offset: usize,
) {
    if usize::from(found.row) + row_offset >= visible_rows
        || usize::from(found.start_column) >= visible_columns
    {
        return;
    }
    let end = usize::from(found.end_column).min(visible_columns);
    let width = (end.saturating_sub(usize::from(found.start_column)) as f32 * cell_width)
        .max(cell_width);
    painter.rect(
        Rect::new(
            f32::from(found.start_column) * cell_width,
            (f32::from(found.row) + row_offset as f32) * cell_height,
            width,
            cell_height,
        ),
        Color::hex(0xf4bf75).alpha(0.45),
    );
}

fn selection_text<CB: vt100::Callbacks>(
    parser: &mut vt100::Parser<CB>,
    selection: CellSelection,
) -> String {
    let (screen_rows, screen_columns) = parser.screen().size();
    if screen_rows == 0 || screen_columns == 0 {
        return String::new();
    }
    let previous_scrollback = parser.screen().scrollback();
    let (start, end) = selection.bounds();
    let start_column = start.column.min(screen_columns - 1);
    let end_column = end.column.min(screen_columns - 1);

    let mut lines = Vec::new();

    for row in start.row..=end.row {
        let scrollback = if row < 0 { row.unsigned_abs() } else { 0 };
        parser.screen_mut().set_scrollback(scrollback);
        let screen_row = if row < 0 {
            0
        } else {
            row.min((screen_rows - 1) as isize) as u16
        };
        let screen = parser.screen();
        let first_column = if row == start.row {
            start_column
        } else {
            0
        };
        let final_column = if row == end.row {
            end_column
        } else {
            screen_columns - 1
        };
        let mut line = String::new();
        for column in first_column..=final_column {
            let Some(cell) = screen.cell(screen_row, column) else {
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
    parser.screen_mut().set_scrollback(previous_scrollback);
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
    row_offset: usize,
    hyperlinks: &[HyperlinkSpan],
) {
    let mut urls = urls_in_row(screen, row);
    urls.extend(
        hyperlinks
            .iter()
            .filter(|link| link.row == row)
            .map(|link| (link.start_column, link.end_column, link.url.clone())),
    );
    let is_url_column = |column| {
        urls.iter()
            .any(|(start, end, _)| column >= *start && column <= *end)
    };
    let mut column = 0;
    while column < columns {
        let Some(first) = screen.cell(row, column) else {
            break;
        };
        if let Some(glyph) = special_glyph_at(first) {
            let color = special_glyph_color(first, colors);
            let start = column;
            let mut end = column + 1;
            if glyph_fills_cell_width(glyph) {
                while end < columns {
                    let Some(cell) = screen.cell(row, end) else {
                        break;
                    };
                    if cell.is_wide_continuation()
                        || special_glyph(cell.contents()) != Some(glyph)
                        || special_glyph_color(cell, colors) != color
                    {
                        break;
                    }
                    end += 1;
                }
            }
            let cell_x = f32::from(start) * cell_width;
            let cell_y = (f32::from(row) + row_offset as f32) * cell_height;
            let run_width = f32::from(end - start) * cell_width;
            match glyph {
                SpecialGlyph::Block {
                    left,
                    top,
                    width,
                    height,
                } => painter.rect(
                    joined_glyph_rect(Rect::new(
                        cell_x + cell_width * left,
                        cell_y + cell_height * top,
                        run_width * width,
                        cell_height * height,
                    )),
                    color,
                ),
                SpecialGlyph::HorizontalLine { thickness } => {
                    let line_height = (cell_height * thickness).max(1.0);
                    painter.rect(
                        joined_horizontal_line_rect(Rect::new(
                            cell_x,
                            cell_y + (cell_height - line_height) / 2.0,
                            run_width,
                            line_height,
                        )),
                        color,
                    );
                }
                SpecialGlyph::DoubleHorizontalLine { thickness } => {
                    let line_height = (cell_height * thickness).max(1.0);
                    let gap = line_height;
                    for line_y in [
                        cell_y + (cell_height - gap) / 2.0 - line_height,
                        cell_y + (cell_height + gap) / 2.0,
                    ] {
                        painter.rect(
                            joined_horizontal_line_rect(Rect::new(
                                cell_x,
                                line_y,
                                run_width,
                                line_height,
                            )),
                            color,
                        );
                    }
                }
            }
            column = end;
            continue;
        }
        let inverse = first.inverse();
        let raw_fg = if inverse { first.bgcolor() } else { first.fgcolor() };
        let foreground = colors.from_terminal_color(raw_fg, colors.foreground);
        let bold = first.bold();
        let dim = first.dim();
        let italic = first.italic();
        let underline = first.underline() || is_url_column(column);
        let start = column;
        let mut text = String::new();

        while column < columns {
            let Some(cell) = screen.cell(row, column) else {
                break;
            };
            if special_glyph_at(cell).is_some() {
                break;
            }
            let cell_inverse = cell.inverse();
            let cell_fg = colors.from_terminal_color(
                if cell_inverse { cell.bgcolor() } else { cell.fgcolor() },
                colors.foreground,
            );
            let cell_underline = cell.underline() || is_url_column(column);
            if cell_fg != foreground
                || cell.bold() != bold
                || cell.dim() != dim
                || cell.italic() != italic
                || cell_underline != underline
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
        let y = (f32::from(row) + row_offset as f32) * cell_height;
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
        #[cfg(windows)]
        for cell_column in start..column {
            if screen
                .cell(row, cell_column)
                .is_some_and(|cell| cell.contents() == "~")
            {
                draw_windows_tilde(
                    painter,
                    f32::from(cell_column) * cell_width,
                    y,
                    cell_width,
                    cell_height,
                    foreground,
                );
            }
        }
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
    row_offset: usize,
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
        let y = (f32::from(row) + row_offset as f32) * cell_height;
        let run_width = f32::from(column - start) * cell_width;
        if background != colors.background {
            painter.rect(Rect::new(x, y, run_width, cell_height), background);
        }

        if column == start {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CellPosition, CellSelection, DsrRequest, DsrScanner, GLYPH_EDGE_OVERLAP, HyperlinkSpan,
        Rect, SpecialGlyph, TERMINAL_RESIZE_DEBOUNCE, TERMINAL_RIGHT_EDGE_INSET, TerminalCallbacks,
        append_tilde_if_missing, bracketed_paste, clear_terminal_scrollback, decode_base64_text,
        hyperlink_at, hyperlink_spans, joined_glyph_rect,
        joined_horizontal_line_rect, parse_file_uri,
        preserve_scrolled_off_rows, scrollback_rows,
        search_scrollback, selection_text, sgr_mouse_report, special_glyph, special_glyph_at,
        terminal_columns, terminal_resize_ready, terminal_row_offset, url_at, urls_in_row,
        valid_http_url, wheel_mouse_reports,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn terminal_columns_use_current_window_size_when_canvas_layout_is_stale() {
        let columns = terminal_columns(120.0, 100.5, 10.0);

        assert_eq!(columns, 9);
        assert!(columns as f32 * 10.0 <= 100.5 - TERMINAL_RIGHT_EDGE_INSET);
    }

    #[test]
    fn bracketed_paste_adds_markers_without_changing_text() {
        assert_eq!(
            bracketed_paste("line 1\nline 2"),
            b"\x1b[200~line 1\nline 2\x1b[201~".to_vec()
        );
    }

    #[test]
    fn osc52_accepts_clipboard_writes_but_denies_reads() {
        let mut parser = vt100::Parser::new_with_callbacks(
            2,
            12,
            0,
            TerminalCallbacks {
                allow_osc52_clipboard: true,
                ..TerminalCallbacks::default()
            },
        );
        parser.process(b"\x1b]52;c;dGVzdA==\x07");
        assert_eq!(
            parser.callbacks().pending_clipboard_text.as_deref(),
            Some("test")
        );

        parser.callbacks_mut().pending_clipboard_text = None;
        parser.process(b"\x1b]52;c;?\x07");
        assert_eq!(parser.callbacks().pending_clipboard_text, None);
        assert_eq!(decode_base64_text(b"%%%="), None);

        let mut denied = vt100::Parser::new_with_callbacks(2, 12, 0, TerminalCallbacks::default());
        denied.process(b"\x1b]52;c;dGVzdA==\x07");
        assert_eq!(denied.callbacks().pending_clipboard_text, None);
    }

    #[test]
    fn osc7_updates_directory_and_osc133_tracks_prompt_state() {
        let mut parser = vt100::Parser::new_with_callbacks(2, 12, 0, TerminalCallbacks::default());
        parser.process(b"\x1b]7;file:///tmp/my%20folder\x07\x1b]133;A\x07");
        assert_eq!(
            parser.callbacks().current_directory,
            parse_file_uri(b"file:///tmp/my%20folder")
        );
        assert!(parser.callbacks().shell_markers_seen);
        assert!(parser.callbacks().at_shell_prompt);

        parser.process(b"\x1b]133;C\x07\x1b]133;D;7\x07");
        assert!(!parser.callbacks().at_shell_prompt);
    }

    #[test]
    fn osc8_records_clickable_hyperlink_ranges() {
        let mut parser = vt100::Parser::new_with_callbacks(2, 20, 0, TerminalCallbacks::default());
        parser.process(b"\x1b]8;;https://example.com/a;b\x07text\x1b]8;;\x07");

        assert_eq!(
            parser.callbacks().hyperlinks,
            vec![HyperlinkSpan {
                row: 0,
                start_column: 0,
                end_column: 3,
                url: "https://example.com/a;b".into(),
                label: "text".into(),
            }]
        );
        assert_eq!(
            hyperlink_at(parser.screen(), &parser.callbacks().hyperlinks, 0, 2).as_deref(),
            Some("https://example.com/a;b")
        );
        assert_eq!(
            hyperlink_at(parser.screen(), &parser.callbacks().hyperlinks, 0, 4),
            None
        );
        assert_eq!(
            hyperlink_spans(
                parser.screen(),
                (0, 2),
                (1, 2),
                "https://example.com/a;b".into()
            ),
            vec![
                HyperlinkSpan {
                    row: 0,
                    start_column: 2,
                    end_column: 19,
                    url: "https://example.com/a;b".into(),
                    label: format!("xt{}", " ".repeat(16)),
                },
                HyperlinkSpan {
                    row: 1,
                    start_column: 0,
                    end_column: 1,
                    url: "https://example.com/a;b".into(),
                    label: "  ".into(),
                },
            ]
        );

        parser.process(b"\x1b[1;1Hxxxx");
        assert_eq!(
            hyperlink_at(parser.screen(), &parser.callbacks().hyperlinks, 0, 2),
            None
        );
    }

    #[test]
    fn sgr_mouse_encodes_clicks_modifiers_and_wheel_steps() {
        let position = CellPosition { row: 1, column: 3 };
        assert_eq!(
            sgr_mouse_report(0, position, false, false, 4),
            b"\x1b[<4;4;2M".to_vec()
        );
        assert_eq!(
            sgr_mouse_report(0, position, true, false, 0),
            b"\x1b[<0;4;2m".to_vec()
        );

        let mut remainder = 0.0;
        assert_eq!(
            wheel_mouse_reports(40.0, 20.0, &mut remainder, position, 0),
            vec![b"\x1b[<65;4;2M".to_vec(); 2]
        );
        assert_eq!(remainder, 0.0);
    }

    #[test]
    fn terminal_row_offset_does_not_guess_without_shell_markers() {
        let parser = vt100::Parser::new(4, 12, 10);

        assert_eq!(terminal_row_offset(8, parser.screen(), false, false), 0);
    }

    #[test]
    fn terminal_row_offset_bottom_aligns_marked_shell_prompt() {
        let mut parser =
            vt100::Parser::new_with_callbacks(4, 12, 10, TerminalCallbacks::default());
        parser.process(b"one\r\ntwo");
        parser.process(b"\x1b]133;A\x07");
        let first_offset = terminal_row_offset(8, parser.screen(), true, true);
        let first_cursor_row = parser.screen().cursor_position().0;

        parser.process(b"\x1b[2B");
        let second_offset = terminal_row_offset(8, parser.screen(), true, true);
        let second_cursor_row = parser.screen().cursor_position().0;

        assert_eq!(
            usize::from(first_cursor_row) + first_offset,
            usize::from(second_cursor_row) + second_offset
        );
    }

    #[test]
    fn terminal_row_offset_keeps_content_below_cursor_in_place() {
        let mut parser = vt100::Parser::new(4, 12, 10);
        parser.process(b"\x1b[4;1Hbar\x1b[1;1H");

        assert_eq!(terminal_row_offset(8, parser.screen(), true, true), 0);
    }

    #[test]
    fn terminal_row_offset_uses_shell_markers_to_avoid_shifting_command_output() {
        let mut parser = vt100::Parser::new_with_callbacks(4, 12, 10, TerminalCallbacks::default());
        parser.process(b"one\r\ntwo\x1b]133;C\x07");
        assert_eq!(terminal_row_offset(8, parser.screen(), true, false), 0);

        parser.process(b"\x1b]133;A\x07");
        assert_eq!(terminal_row_offset(8, parser.screen(), true, true), 6);
    }

    #[test]
    fn terminal_row_offset_does_not_shift_alternate_screen_programs() {
        let mut parser = vt100::Parser::new(4, 12, 10);
        parser.process(b"\x1b[?1049h");

        assert_eq!(terminal_row_offset(8, parser.screen(), false, false), 0);
    }

    #[test]
    fn terminal_resize_waits_for_a_stable_size() {
        let start = Instant::now();
        let mut pending = None;

        assert!(!terminal_resize_ready(
            (24, 80),
            (30, 100),
            &mut pending,
            start
        ));
        assert!(!terminal_resize_ready(
            (24, 80),
            (30, 100),
            &mut pending,
            start + Duration::from_millis(50)
        ));
        assert!(!terminal_resize_ready(
            (24, 80),
            (31, 100),
            &mut pending,
            start + Duration::from_millis(60)
        ));
        assert!(!terminal_resize_ready(
            (24, 80),
            (31, 100),
            &mut pending,
            start + TERMINAL_RESIZE_DEBOUNCE - Duration::from_millis(1)
        ));
        assert!(terminal_resize_ready(
            (24, 80),
            (31, 100),
            &mut pending,
            start + TERMINAL_RESIZE_DEBOUNCE + Duration::from_millis(60)
        ));
        assert!(pending.is_none());
    }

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
    fn clear_scrollback_sequence_is_detected_across_reads() {
        let mut scanner = DsrScanner::default();

        assert!(scanner.scan(b"\x1b[3").is_empty());
        assert_eq!(scanner.scan(b"J"), vec![DsrRequest::ClearScrollback]);
    }

    #[test]
    fn block_and_line_glyphs_use_cell_filling_shapes() {
        for glyph in ["█", "▀", "▄"] {
            assert!(matches!(
                special_glyph(glyph),
                Some(SpecialGlyph::Block { .. })
            ));
        }
        assert_eq!(
            special_glyph("-"),
            Some(SpecialGlyph::HorizontalLine { thickness: 0.04 })
        );
        assert_eq!(
            special_glyph("─"),
            Some(SpecialGlyph::HorizontalLine { thickness: 0.08 })
        );
        assert!(special_glyph("x").is_none());
        let mut parser = vt100::Parser::new(1, 1, 0);
        parser.process(b"~");
        let tilde = parser.screen().cell(0, 0).expect("tilde cell");
        assert_eq!(tilde.contents(), "~");
        assert!(special_glyph_at(tilde).is_none());
    }

    #[test]
    fn keyboard_tilde_fallback_does_not_duplicate_committed_text() {
        let mut empty = String::new();
        append_tilde_if_missing(&mut empty, true);
        assert_eq!(empty, "~");

        let mut committed = "~".to_owned();
        append_tilde_if_missing(&mut committed, true);
        assert_eq!(committed, "~");

        let mut no_key = String::new();
        append_tilde_if_missing(&mut no_key, false);
        assert!(no_key.is_empty());
    }

    #[test]
    fn block_glyphs_after_text_are_recognized_as_separate_cells() {
        let mut parser = vt100::Parser::new(1, 4, 0);
        parser.process("a▀▄█".as_bytes());
        let screen = parser.screen();

        assert!(special_glyph_at(screen.cell(0, 0).expect("text cell")).is_none());
        for column in 1..4 {
            assert!(special_glyph_at(
                screen.cell(0, column).expect("block glyph cell")
            )
            .is_some());
        }
    }

    #[test]
    fn scrollback_search_finds_case_insensitive_matches_without_changing_view() {
        let mut parser = vt100::Parser::new(2, 12, 20);
        parser.process(b"Needle\r\nmiddle\r\nneedle here\r\nlast");
        parser.screen_mut().set_scrollback(1);

        let matches = search_scrollback(&mut parser, "NEEDLE");

        assert_eq!(matches.len(), 2);
        assert_eq!(parser.screen().scrollback(), 1);
        assert_ne!(matches[0].scrollback, matches[1].scrollback);
    }

    #[test]
    fn ctrl_click_url_detection_trims_punctuation_and_rejects_other_schemes() {
        let mut parser = vt100::Parser::new(1, 48, 0);
        parser.process(b"Open https://example.com/path.");

        assert_eq!(
            urls_in_row(parser.screen(), 0),
            vec![(5, 28, "https://example.com/path".into())]
        );
        assert_eq!(
            url_at(parser.screen(), 0, 14),
            Some("https://example.com/path".into())
        );
        assert_eq!(url_at(parser.screen(), 0, 29), None);
        parser.process(b"\r\nfile://example.com");
        assert_eq!(url_at(parser.screen(), 0, 10), None);
        assert!(!valid_http_url("https://?query"));
        assert!(!valid_http_url("https://"));
        assert!(valid_http_url("https://example.com/path"));
    }

    #[test]
    fn parser_handles_documented_colors_alternate_screen_and_input_modes() {
        let mut parser = vt100::Parser::new(2, 12, 10);
        parser.process(b"\x1b[38;2;12;34;56mcolor\x1b[?1h\x1b[?2004h\x1b[?1002h\x1b[?1006h");

        assert_eq!(
            parser.screen().cell(0, 0).expect("colored cell").fgcolor(),
            vt100::Color::Rgb(12, 34, 56)
        );
        assert!(parser.screen().application_cursor());
        assert!(parser.screen().bracketed_paste());
        assert_eq!(
            parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::ButtonMotion
        );
        assert_eq!(
            parser.screen().mouse_protocol_encoding(),
            vt100::MouseProtocolEncoding::Sgr
        );

        parser.process(b"\x1b[?1049halternate");
        assert!(parser.screen().alternate_screen());
        assert_eq!(
            parser.screen().cell(0, 0).expect("alternate-screen cell").contents(),
            "a"
        );

        parser.process(b"\x1b[?1049l");
        assert!(!parser.screen().alternate_screen());
        assert_eq!(
            parser.screen().cell(0, 0).expect("restored cell").contents(),
            "c"
        );
    }

    #[test]
    fn joined_glyph_rectangles_overlap_to_hide_fractional_pixel_seams() {
        let rect = joined_glyph_rect(Rect::new(10.0, 20.0, 8.0, 16.0));

        assert_eq!(rect.x, 10.0 - GLYPH_EDGE_OVERLAP);
        assert_eq!(rect.y, 20.0 - GLYPH_EDGE_OVERLAP);
        assert_eq!(rect.w, 8.0 + GLYPH_EDGE_OVERLAP * 2.0);
        assert_eq!(rect.h, 16.0 + GLYPH_EDGE_OVERLAP * 2.0);
    }

    #[test]
    fn joined_horizontal_lines_overlap_only_at_their_ends() {
        let rect = joined_horizontal_line_rect(Rect::new(10.0, 20.0, 8.0, 1.0));

        assert_eq!(rect.x, 10.0 - GLYPH_EDGE_OVERLAP);
        assert_eq!(rect.y, 20.0);
        assert_eq!(rect.w, 8.0 + GLYPH_EDGE_OVERLAP * 2.0);
        assert_eq!(rect.h, 1.0);
    }

    #[test]
    fn clearing_scrollback_preserves_visible_state_and_input_modes() {
        let mut parser = vt100::Parser::new(2, 8, 10);
        parser.process(b"one\r\ntwo\r\nthree\x1b[?1h");
        let screen = parser.screen();
        assert!(screen.scrollback() > 0);
        let cursor = screen.cursor_position();
        let contents = screen.contents();
        parser.screen_mut().set_scrollback(1);
        clear_terminal_scrollback(&mut parser, 10);

        assert_eq!(parser.screen().scrollback(), 0);
        assert_eq!(parser.screen().cursor_position(), cursor);
        assert!(parser.screen().application_cursor());
        assert_eq!(parser.screen().contents(), contents);
    }

    #[test]
    fn shrinking_screen_moves_removed_top_rows_into_scrollback() {
        let mut parser = vt100::Parser::new(4, 12, 20);
        parser.process(b"one\r\ntwo\r\nthree\r\nfour");

        preserve_scrolled_off_rows(&mut parser, 2);
        parser.screen_mut().set_size(2, 12);

        assert_eq!(
            parser.screen().rows(0, 12).collect::<Vec<_>>(),
            ["three", "four"]
        );
        assert_eq!(parser.screen().cursor_position().0, 1);
        parser.process(b"!");
        assert_eq!(
            parser.screen().rows(0, 12).collect::<Vec<_>>(),
            ["three", "four!"]
        );
        parser.screen_mut().set_scrollback(2);
        assert_eq!(
            parser.screen().rows(0, 12).collect::<Vec<_>>(),
            ["one", "two"]
        );
        parser.screen_mut().set_scrollback(0);
        preserve_scrolled_off_rows(&mut parser, 2);
        parser.screen_mut().set_size(2, 12);
        assert_eq!(
            parser.screen().rows(0, 12).collect::<Vec<_>>(),
            ["four!", ""]
        );
        parser.screen_mut().set_scrollback(3);
        assert_eq!(
            parser.screen().rows(0, 12).collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
        parser.screen_mut().set_scrollback(0);
        parser.screen_mut().set_size(4, 12);
        assert_eq!(
            parser.screen().rows(0, 12).collect::<Vec<_>>(),
            ["four!", "", "", ""]
        );
        parser.screen_mut().set_scrollback(3);
        assert_eq!(
            parser.screen().rows(0, 12).collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
    }

    #[test]
    fn selection_copies_inclusive_cells_across_rows() {
        let mut parser = vt100::Parser::new(2, 8, 0);
        parser.process(b"one\r\n two");
        let selection = CellSelection {
            anchor: CellPosition { row: 0, column: 1 },
            focus: CellPosition { row: 1, column: 3 },
        };

        assert_eq!(selection_text(&mut parser, selection), "ne\n two");
        assert_eq!(
            selection_text(
                &mut parser,
                CellSelection {
                    anchor: selection.focus,
                    focus: selection.anchor,
                }
            ),
            "ne\n two"
        );
    }

    #[test]
    fn selection_copies_across_scrollback_rows_and_restores_view() {
        let mut parser = vt100::Parser::new(2, 8, 10);
        parser.process(b"zero\r\none\r\ntwo\r\nthree");
        parser.screen_mut().set_scrollback(1);
        let selection = CellSelection {
            anchor: CellPosition { row: -1, column: 0 },
            focus: CellPosition { row: 0, column: 2 },
        };

        assert_eq!(selection_text(&mut parser, selection), "one\ntwo");
        assert_eq!(parser.screen().scrollback(), 1);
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
