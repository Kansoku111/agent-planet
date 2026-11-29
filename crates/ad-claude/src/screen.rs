//! The server's copy of Claude Code's screen: what a window that attaches gets,
//! and what the approval questions are read from.
//!
//! The old app ran a headless xterm.js with `@xterm/addon-serialize`.
//! [`Mirror::serialize`] writes the same kind of stream (history, screen, cursor
//! and modes) for the window's xterm.js to replay. alacritty_terminal was picked
//! over vt100 because it keeps both screens reachable (the normal one under the
//! alternate screen too), rewraps lines on resize and takes any history size.
//! Its character widths (unicode-width: East Asian wide 2, ambiguous 1) match
//! the window's Unicode 11 tables.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};

/// Lines of history kept above the screen (the old app's value).
const SCROLLBACK: usize = 3000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

struct GridSize(Size);

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn screen_lines(&self) -> usize {
        usize::from(self.0.rows.max(1))
    }
    fn columns(&self) -> usize {
        usize::from(self.0.cols.max(2))
    }
}

/// Keeps the window titles the program sets. Replies the terminal would send
/// (cursor position and the like) are dropped: only the window in control
/// answers, as in the old app.
#[derive(Clone, Default)]
struct Titles(Arc<Mutex<Vec<String>>>);

impl EventListener for Titles {
    fn send_event(&self, event: Event) {
        if let Event::Title(title) = event {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).push(title);
        }
    }
}

/// One row of the screen as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenRow {
    /// The text, without the trailing spaces.
    pub text: String,
    /// It continues the row above, which reached the right edge.
    pub wrapped: bool,
    /// Something other than a space is in the last column.
    pub filled: bool,
}

pub struct Mirror {
    term: Term<Titles>,
    parser: Processor,
    titles: Titles,
}

impl Mirror {
    pub fn new(size: Size) -> Mirror {
        let titles = Titles::default();
        let config = Config {
            scrolling_history: SCROLLBACK,
            ..Config::default()
        };
        Mirror {
            term: Term::new(config, &GridSize(size), titles.clone()),
            parser: Processor::new(),
            titles,
        }
    }

    /// Applies output of the program. Returns the titles it set.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.parser.advance(&mut self.term, bytes);
        // A synchronized update holds its output back until it ends. The copy
        // has no frames to show, so it applies everything at once, as the old
        // headless terminal did.
        if self.parser.sync_bytes_count() > 0 || self.parser.sync_timeout().sync_timeout().is_some()
        {
            self.parser.stop_sync(&mut self.term);
        }
        std::mem::take(&mut *self.titles.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn size(&self) -> Size {
        Size {
            cols: self.term.columns() as u16,
            rows: self.term.screen_lines() as u16,
        }
    }

    pub fn resize(&mut self, size: Size) {
        self.term.resize(GridSize(size));
    }

    /// The visible screen, top to bottom.
    pub fn screen_rows(&self) -> Vec<ScreenRow> {
        let grid = self.term.grid();
        let columns = grid.columns();
        let first = -(grid.history_size() as i32);
        (0..grid.screen_lines() as i32)
            .map(|line| {
                let row = &grid[Line(line)];
                let wrapped = line > first && wraps(&grid[Line(line - 1)], columns);
                let mut text = String::with_capacity(columns);
                for column in 0..columns {
                    let cell = &row[Column(column)];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    push_cell_text(&mut text, cell);
                }
                let last = &row[Column(columns - 1)];
                let filled =
                    last.flags.contains(Flags::WIDE_CHAR_SPACER) || !last.c.is_whitespace();
                text.truncate(text.trim_end().len());
                ScreenRow {
                    text,
                    wrapped,
                    filled,
                }
            })
            .collect()
    }

    /// A stream that draws this terminal on a fresh one of the same size:
    /// history, screen, cursor, colors and the modes the program turned on.
    pub fn serialize(&mut self) -> String {
        let mut out = String::new();
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            // Draw the normal screen under the alternate one too, so leaving
            // the alternate screen later shows it. Switching to the alternate
            // screen clears it, so it is kept aside meanwhile.
            let alternate = self.term.grid().clone();
            self.term.swap_alt();
            write_grid(&mut out, self.term.grid());
            self.term.swap_alt();
            *self.term.grid_mut() = alternate;
            out.push_str("\x1b[0m\x1b[?1049h\x1b[H");
            write_grid(&mut out, self.term.grid());
        } else {
            write_grid(&mut out, self.term.grid());
        }
        write_modes(&mut out, *self.term.mode());
        out
    }

    /// Whether the program asked for pasted text to be marked as such.
    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }
}

fn wraps(row: &Row<Cell>, columns: usize) -> bool {
    row[Column(columns - 1)].flags.contains(Flags::WRAPLINE)
}

fn push_cell_text(text: &mut String, cell: &Cell) {
    if cell
        .flags
        .intersects(Flags::LEADING_WIDE_CHAR_SPACER | Flags::HIDDEN)
    {
        text.push(' ');
        return;
    }
    // A tab leaves its character in the cell; on screen it is blank.
    text.push(if cell.c == '\t' { ' ' } else { cell.c });
    text.extend(cell.zerowidth().into_iter().flatten());
}

/// The look of a cell, as the SGR parameters that set it.
#[derive(Clone, Copy, PartialEq)]
struct Style {
    fg: Color,
    bg: Color,
    flags: Flags,
    underline: Option<Color>,
}

const LOOK: Flags = Flags::INVERSE
    .union(Flags::BOLD)
    .union(Flags::DIM)
    .union(Flags::ITALIC)
    .union(Flags::UNDERLINE)
    .union(Flags::DOUBLE_UNDERLINE)
    .union(Flags::UNDERCURL)
    .union(Flags::DOTTED_UNDERLINE)
    .union(Flags::DASHED_UNDERLINE)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT);

/// Looks that show on a blank cell.
const SHOWS_ON_BLANK: Flags = Flags::INVERSE
    .union(Flags::UNDERLINE)
    .union(Flags::DOUBLE_UNDERLINE)
    .union(Flags::UNDERCURL)
    .union(Flags::DOTTED_UNDERLINE)
    .union(Flags::DASHED_UNDERLINE)
    .union(Flags::STRIKEOUT);

const PLAIN: Style = Style {
    fg: Color::Named(NamedColor::Foreground),
    bg: Color::Named(NamedColor::Background),
    flags: Flags::empty(),
    underline: None,
};

impl Style {
    fn of(cell: &Cell) -> Style {
        Style {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags & LOOK,
            underline: cell.underline_color(),
        }
    }

    fn sgr(&self, out: &mut String) {
        out.push_str("\x1b[0");
        let flags = [
            (Flags::BOLD, "1"),
            (Flags::DIM, "2"),
            (Flags::ITALIC, "3"),
            (Flags::UNDERLINE, "4"),
            (Flags::DOUBLE_UNDERLINE, "4:2"),
            (Flags::UNDERCURL, "4:3"),
            (Flags::DOTTED_UNDERLINE, "4:4"),
            (Flags::DASHED_UNDERLINE, "4:5"),
            (Flags::INVERSE, "7"),
            (Flags::HIDDEN, "8"),
            (Flags::STRIKEOUT, "9"),
        ];
        for (flag, code) in flags {
            if self.flags.contains(flag) {
                out.push(';');
                out.push_str(code);
            }
        }
        color(out, self.fg, 30);
        color(out, self.bg, 40);
        if let Some(underline) = self.underline {
            match underline {
                Color::Indexed(index) => {
                    let _ = write!(out, ";58;5;{index}");
                }
                Color::Spec(rgb) => {
                    let _ = write!(out, ";58;2;{};{};{}", rgb.r, rgb.g, rgb.b);
                }
                Color::Named(_) => {}
            }
        }
        out.push('m');
    }
}

/// `base` is 30 for the text and 40 for the background.
fn color(out: &mut String, color: Color, base: u16) {
    match color {
        Color::Named(named) => {
            let index = named as usize;
            if index < 8 {
                let _ = write!(out, ";{}", usize::from(base) + index);
            } else if index < 16 {
                let _ = write!(out, ";{}", usize::from(base) + 60 + index - 8);
            }
            // The default colors need nothing: the style starts with a reset.
        }
        Color::Indexed(index) => {
            let _ = write!(out, ";{};5;{index}", base + 8);
        }
        Color::Spec(rgb) => {
            let _ = write!(out, ";{};2;{};{};{}", base + 8, rgb.r, rgb.g, rgb.b);
        }
    }
}

fn shows(cell: &Cell) -> bool {
    !(cell.c == ' ' || cell.c == '\t')
        || cell.bg != PLAIN.bg
        || cell.flags.intersects(SHOWS_ON_BLANK)
        || cell.zerowidth().is_some()
}

/// How many columns of a row need to be written.
fn used(row: &Row<Cell>, columns: usize) -> usize {
    if wraps(row, columns) {
        return columns;
    }
    (0..columns)
        .rev()
        .find(|column| shows(&row[Column(*column)]))
        .map_or(0, |column| column + 1)
}

struct Writer<'a> {
    out: &'a mut String,
    style: Style,
}

impl Writer<'_> {
    fn set(&mut self, style: Style) {
        if self.style != style {
            style.sgr(self.out);
            self.style = style;
        }
    }

    fn cell(&mut self, cell: &Cell) {
        self.set(Style::of(cell));
        self.out.push(if cell.c == '\t' { ' ' } else { cell.c });
        self.out.extend(cell.zerowidth().into_iter().flatten());
    }
}

/// Writes the history and the screen of one grid, then puts the cursor and
/// the pen where they are.
fn write_grid(out: &mut String, grid: &Grid<Cell>) {
    let columns = grid.columns();
    let lines = grid.screen_lines() as i32;
    let history = grid.history_size() as i32;
    let cursor = &grid.cursor;
    // With history every screen row is written, so the screen ends up at the
    // bottom. Without, the rows below the last used one stay untouched.
    let end = if history > 0 {
        lines - 1
    } else {
        (0..lines)
            .rev()
            .find(|line| used(&grid[Line(*line)], columns) > 0)
            .unwrap_or(0)
            .max(cursor.point.line.0)
    };
    let mut writer = Writer { out, style: PLAIN };
    let mut continues = false;
    for line in -history..=end {
        let row = &grid[Line(line)];
        let mut length = used(row, columns);
        if line > -history {
            if continues {
                // The terminal wraps when the next character arrives.
                length = length.max(1);
            } else {
                // A background color would fill the line a scroll brings in.
                writer.set(PLAIN);
                writer.out.push_str("\r\n");
            }
        }
        for column in 0..length {
            let cell = &row[Column(column)];
            // The spacers come back by themselves with the wide character.
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            writer.cell(cell);
        }
        continues = line < end && wraps(row, columns);
    }
    writer.set(PLAIN);
    let row = &grid[Line(cursor.point.line.0)];
    let mut column = cursor.point.column.0.min(columns - 1);
    if cursor.input_needs_wrap {
        // The cursor waits past the last column: writing that cell again
        // leaves the terminal in the same state.
        if row[Column(column)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            column = column.saturating_sub(1);
        }
        let _ = write!(
            writer.out,
            "\x1b[{};{}H",
            cursor.point.line.0 + 1,
            column + 1
        );
        writer.cell(&row[Column(column)]);
    } else {
        let _ = write!(
            writer.out,
            "\x1b[{};{}H",
            cursor.point.line.0 + 1,
            column + 1
        );
    }
    writer.set(Style::of(&cursor.template));
}

fn write_modes(out: &mut String, mode: TermMode) {
    let on = [
        (TermMode::APP_CURSOR, "\x1b[?1h"),
        (TermMode::APP_KEYPAD, "\x1b="),
        (TermMode::BRACKETED_PASTE, "\x1b[?2004h"),
        (TermMode::INSERT, "\x1b[4h"),
        (TermMode::MOUSE_REPORT_CLICK, "\x1b[?1000h"),
        (TermMode::MOUSE_DRAG, "\x1b[?1002h"),
        (TermMode::MOUSE_MOTION, "\x1b[?1003h"),
        (TermMode::FOCUS_IN_OUT, "\x1b[?1004h"),
        (TermMode::UTF8_MOUSE, "\x1b[?1005h"),
        (TermMode::SGR_MOUSE, "\x1b[?1006h"),
    ];
    for (flag, sequence) in on {
        if mode.contains(flag) {
            out.push_str(sequence);
        }
    }
    if !mode.contains(TermMode::LINE_WRAP) {
        out.push_str("\x1b[?7l");
    }
    if !mode.contains(TermMode::SHOW_CURSOR) {
        out.push_str("\x1b[?25l");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size { cols: 20, rows: 5 };

    fn mirror(output: &str) -> Mirror {
        let mut mirror = Mirror::new(SIZE);
        mirror.feed(output.as_bytes());
        mirror
    }

    /// Everything a viewer would see: all cells with their looks, the cursor
    /// and the modes.
    fn picture(mirror: &Mirror) -> (Vec<String>, (i32, usize, bool), TermMode) {
        let grid = mirror.term.grid();
        let rows = (-(grid.history_size() as i32)..grid.screen_lines() as i32)
            .map(|line| {
                let row = &grid[Line(line)];
                (0..grid.columns())
                    .map(|column| {
                        let cell = &row[Column(column)];
                        let mut look = String::new();
                        Style::of(cell).sgr(&mut look);
                        let c = if cell.c == '\t' { ' ' } else { cell.c };
                        // Where a row wraps shows when the window is resized.
                        let wrap = cell.flags.contains(Flags::WRAPLINE);
                        format!("{c}{:?}{look}{wrap}", cell.zerowidth())
                    })
                    .collect::<String>()
            })
            .collect();
        let cursor = &grid.cursor;
        (
            rows,
            (
                cursor.point.line.0,
                cursor.point.column.0,
                cursor.input_needs_wrap,
            ),
            *mirror.term.mode(),
        )
    }

    /// The serialized stream must draw the same terminal on a fresh one.
    #[track_caller]
    fn replays(output: &str) -> Mirror {
        let mut original = mirror(output);
        let before = picture(&original);
        let serialized = original.serialize();
        assert_eq!(picture(&original), before, "serializing changed the screen");
        let copy = mirror(&serialized);
        assert_eq!(picture(&copy), before, "replayed from {serialized:?}");
        // What follows lands in the same place with the same pen.
        let (mut original, mut copy) = (original, copy);
        original.feed(b"+next\r\nline");
        copy.feed(b"+next\r\nline");
        assert_eq!(
            picture(&copy),
            picture(&original),
            "continued from {serialized:?}"
        );
        mirror(output)
    }

    #[test]
    fn text_colors_and_japanese_replay() {
        replays(
            "plain \x1b[1;31mbold red\x1b[0m\r\n\x1b[38;5;208;48;2;1;2;3m色つき\x1b[0m 全角ａｂｃ",
        );
        replays("\x1b[4:3;58;5;9mcurl\x1b[0m \x1b[2;3;7;9mmix\x1b[0m\x1b[92;104m bright \x1b[0m");
        replays("a\r\n\r\n\r\nb\x1b[2;7H");
        replays("e\u{301}gg\r\n");
        // The pen stays as the program left it.
        replays("\x1b[44mblue background\r\nstill");
    }

    #[test]
    fn wrapped_rows_stay_wrapped_and_history_comes_along() {
        replays(&"0123456789".repeat(5));
        // A wide character that does not fit in the last column.
        replays("0123456789012345678漢字の行");
        replays(&"漢".repeat(25));
        // The cursor waiting past the last column.
        replays("0123456789012345678z");
        replays("012345678901234567漢");
        // More lines than the screen: the earlier ones are history.
        let long: String = (0..40).map(|n| format!("line {n}\r\n")).collect();
        let mirror = replays(&long);
        assert_eq!(mirror.term.grid().history_size(), 36);
        replays(&format!("{long}\x1b[2J\x1b[Hcleared"));
        replays(&format!("\x1b[41m{long}\x1b[0m"));
    }

    #[test]
    fn the_alternate_screen_keeps_the_normal_one_under_it() {
        let output = "shell line\r\nsecond\x1b[?1049h\x1b[2J\x1b[Hfull screen app\x1b[3;5H";
        replays(output);
        let mut original = mirror(output);
        let mut copy = mirror(&original.serialize());
        for terminal in [&mut original, &mut copy] {
            terminal.feed(b"\x1b[?1049l");
        }
        assert_eq!(picture(&copy), picture(&original));
        assert_eq!(copy.screen_rows()[1].text, "second");
    }

    #[test]
    fn modes_come_back() {
        let mirror = replays("\x1b[?2004h\x1b[?1h\x1b[?25l\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b=x");
        assert!(mirror.bracketed_paste());
    }

    #[test]
    fn a_synchronized_update_applies_without_waiting_for_its_end() {
        let mut mirror = mirror("\x1b[?2026h\x1b[Hhalf a frame");
        assert_eq!(mirror.screen_rows()[0].text, "half a frame");
        mirror.feed(b", the rest\x1b[?2026l!");
        assert_eq!(mirror.screen_rows()[0].text, "half a frame, the re");
    }

    #[test]
    fn titles_and_rows_are_read() {
        let mut mirror = Mirror::new(SIZE);
        assert_eq!(
            mirror.feed(b"\x1b]0;first\x07\x1b]2;second\x1b\\"),
            ["first", "second"]
        );
        mirror.feed("ab\x1b[31m 漢字 \r\n12345678901234567890wrap".as_bytes());
        let rows = mirror.screen_rows();
        assert_eq!(rows[0].text, "ab 漢字");
        assert!(!rows[0].filled && !rows[0].wrapped);
        assert_eq!(rows[1].text, "12345678901234567890");
        assert!(rows[1].filled && !rows[1].wrapped);
        assert_eq!(rows[2].text, "wrap");
        assert!(rows[2].wrapped);
    }

    #[test]
    fn resizing_rewraps_the_lines() {
        let mut mirror = mirror("a line that is longer than twenty columns");
        mirror.resize(Size { cols: 50, rows: 5 });
        assert_eq!(mirror.size(), Size { cols: 50, rows: 5 });
        assert_eq!(
            mirror.screen_rows()[0].text,
            "a line that is longer than twenty columns"
        );
    }
}
