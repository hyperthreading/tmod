//! A model of what the outer terminal is showing, built by reading the same
//! bytes it receives. It exists so wrapped URLs can be found and re-linked;
//! it never changes the stream itself.
//!
//! The model must never claim more than it knows, because a patch written to
//! the wrong place corrupts the display. Two rules keep it honest:
//!
//! * `anchored` says whether the model's row numbers are the terminal's real
//!   row numbers. Until an absolute position is seen, the model only tracks
//!   rows relative to the cursor, keeps its cursor at or above the real one,
//!   and forgets all content ("fog") whenever an operation could behave
//!   differently depending on where the cursor really is.
//! * Anything it does not understand makes it lose track entirely.

use std::collections::HashMap;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

/// `Cell::link` value for a hyperlink the program set itself. Larger values are ours.
pub const APP_LINK: u32 = 1;

/// A program that enables synchronized output and never disables it is ignored after this.
const SYNC_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
pub enum Color {
    #[default]
    Default,
    /// The 16 named colors, kept apart from `Indexed` because bold may brighten them.
    Basic(u8),
    Indexed(u8),
    Rgb(u8, u8, u8),
}

const BOLD: u8 = 1;
const DIM: u8 = 2;
const ITALIC: u8 = 4;
const BLINK: u8 = 8;
const INVERSE: u8 = 16;
const HIDDEN: u8 = 32;
const STRIKE: u8 = 64;
const OVERLINE: u8 = 128;

/// The graphic rendition text is drawn with.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
pub struct Pen {
    flags: u8,
    /// 0 none, 1 single, 2 double, 3 curly, 4 dotted, 5 dashed.
    underline: u8,
    fg: Color,
    bg: Color,
    ul: Color,
}

impl Pen {
    /// Append the SGR sequence that selects exactly this pen.
    pub fn write_sgr(&self, out: &mut Vec<u8>) {
        let mut s = String::from("\x1b[0");
        for (bit, code) in [
            (BOLD, 1),
            (DIM, 2),
            (ITALIC, 3),
            (BLINK, 5),
            (INVERSE, 7),
            (HIDDEN, 8),
            (STRIKE, 9),
            (OVERLINE, 53),
        ] {
            if self.flags & bit != 0 {
                s += &format!(";{code}");
            }
        }
        match self.underline {
            0 => {}
            1 => s += ";4",
            n => s += &format!(";4:{n}"),
        }
        for (color, normal, bright, extended) in [(self.fg, 30, 90, 38), (self.bg, 40, 100, 48)] {
            match color {
                Color::Default => {}
                Color::Basic(n) if n < 8 => s += &format!(";{}", normal + n),
                Color::Basic(n) => s += &format!(";{}", bright + n - 8),
                Color::Indexed(n) => s += &format!(";{extended};5;{n}"),
                Color::Rgb(r, g, b) => s += &format!(";{extended};2;{r};{g};{b}"),
            }
        }
        match self.ul {
            Color::Default => {}
            Color::Basic(n) | Color::Indexed(n) => s += &format!(";58:5:{n}"),
            Color::Rgb(r, g, b) => s += &format!(";58:2::{r}:{g}:{b}"),
        }
        s.push('m');
        out.extend_from_slice(s.as_bytes());
    }

    /// Append the SGR sequence that selects this pen's background and changes nothing else.
    pub fn write_background(&self, out: &mut Vec<u8>) {
        let s = match self.bg {
            Color::Default => "\x1b[49m".to_string(),
            Color::Basic(n) if n < 8 => format!("\x1b[{}m", 40 + n),
            Color::Basic(n) => format!("\x1b[{}m", 100 + n - 8),
            Color::Indexed(n) => format!("\x1b[48;5;{n}m"),
            Color::Rgb(r, g, b) => format!("\x1b[48;2;{r};{g};{b}m"),
        };
        out.extend_from_slice(s.as_bytes());
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Cell {
    pub ch: char,
    /// 1 or 2; 0 marks the second half of a wide character.
    pub width: u8,
    pub pen: u32,
    /// 0 for none, `APP_LINK`, or a link id of ours.
    pub link: u32,
}

const BLANK: Cell = Cell { ch: ' ', width: 1, pen: 0, link: 0 };

#[derive(Clone, Debug)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// Every cell from this one on is blank, which saves clearing what is already clear.
    /// Not necessarily the first such cell.
    used: usize,
    /// A character whose width terminals disagree on was drawn here, so the
    /// columns of everything on the row are uncertain.
    pub tainted: bool,
}

#[derive(Clone, Copy)]
struct Saved {
    row: usize,
    col: usize,
    pen: Pen,
    anchored: bool,
    /// What a terminal keeps with the position: a wrap that was pending there, whether rows
    /// count from the scroll region, and the character sets.
    wrap_pending: bool,
    origin: bool,
    graphics: [bool; 2],
    shifted: bool,
}

impl Saved {
    /// What restoring gives when nothing was saved.
    fn home(anchored: bool) -> Saved {
        Saved { row: 0, col: 0, pen: Pen::default(), anchored, wrap_pending: false, origin: false, graphics: [false; 2], shifted: false }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Ground,
    Esc,
    EscInter,
    Csi,
    Osc,
    OscEsc,
    Str,
    StrEsc,
}

/// The numeric parameters of a control sequence, kept without allocating:
/// `1;38:2::9:8:7` is two parameters, the second with sub-parameters.
struct Params {
    values: [u16; 64],
    /// Where each parameter's values end in `values`.
    ends: [u8; 32],
    count: usize,
}

impl Params {
    fn parse(body: &[u8]) -> Params {
        let mut params = Params { values: [0; 64], ends: [0; 32], count: 0 };
        let mut used = 0;
        for param in body.split(|&b| b == b';') {
            if params.count == params.ends.len() {
                break;
            }
            for digits in param.split(|&b| b == b':') {
                if used == params.values.len() {
                    break;
                }
                params.values[used] =
                    digits.iter().fold(0u16, |n, &d| n.saturating_mul(10).saturating_add((d as u16).saturating_sub(48)));
                used += 1;
            }
            params.ends[params.count] = used as u8;
            params.count += 1;
        }
        params
    }

    fn len(&self) -> usize {
        self.count
    }

    fn get(&self, index: usize) -> Option<&[u16]> {
        if index >= self.count {
            return None;
        }
        let start = if index == 0 { 0 } else { self.ends[index - 1] as usize };
        Some(&self.values[start..self.ends[index] as usize])
    }

    fn iter(&self) -> impl Iterator<Item = &[u16]> {
        (0..self.count).filter_map(|index| self.get(index))
    }
}

impl Row {
    fn blank(cols: usize) -> Row {
        Row { cells: vec![BLANK; cols], used: 0, tainted: false }
    }

    fn clear(&mut self) {
        self.cells[..self.used].fill(BLANK);
        self.used = 0;
        self.tainted = false;
    }
}

pub struct Screen {
    rows: usize,
    cols: usize,
    grids: [Vec<Row>; 2],
    alt: bool,
    row: usize,
    col: usize,
    /// The cursor sits on the last column and the next character wraps first.
    wrap_pending: bool,
    pen: Pen,
    pen_id: u32,
    /// The pen in use before this one.
    pen_before: u32,
    pens: Vec<Pen>,
    pen_ids: HashMap<Pen, u32>,
    app_link: bool,
    top: usize,
    bottom: usize,
    anchored: bool,
    /// How many times the content has been forgotten, for tests that compare it.
    #[cfg(all(test, feature = "ghostty"))]
    forgotten: usize,
    origin: bool,
    margins: bool,
    autowrap: bool,
    insert: bool,
    graphics: [bool; 2],
    shifted: bool,
    custom_tabs: bool,
    sync_since: Option<Instant>,
    saved: [Saved; 2],
    last_char: Option<char>,
    /// How many cursor position requests the program has sent.
    pub cpr_queries: u32,
    /// A character went to the next row because the previous one filled the last column.
    autowrapped: bool,
    /// A repeat (`CSI b`) that was asked for and left to whoever takes it (see `take_repeat`).
    repeat: Option<(char, usize)>,
    /// Mouse reporting modes the program has switched on, one bit each (see `mouse_bit`).
    mouse: u8,
    /// Only the cursor and modes are followed, not what is on the screen (see `without_content`).
    blind: bool,
    /// Nothing is meant to be drawn from this column on (see `watch_past`).
    edge: usize,
    /// A row where something was drawn at or past `edge` since this was last asked.
    spilled: Option<usize>,

    state: State,
    utf8: [u8; 4],
    utf8_len: usize,
    utf8_need: usize,
    params: Vec<u8>,
    inter: Vec<u8>,
    string: Vec<u8>,
    string_kind: u8,
}

impl Screen {
    pub fn new(rows: usize, cols: usize) -> Screen {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let grid = vec![Row::blank(cols); rows];
        let unknown = Saved::home(false);
        Screen {
            rows,
            cols,
            grids: [grid.clone(), grid],
            alt: false,
            row: 0,
            col: 0,
            wrap_pending: false,
            pen: Pen::default(),
            pen_id: 0,
            pen_before: 0,
            pens: vec![Pen::default()],
            pen_ids: HashMap::from([(Pen::default(), 0)]),
            app_link: false,
            top: 0,
            bottom: rows - 1,
            anchored: false,
            #[cfg(all(test, feature = "ghostty"))]
            forgotten: 0,
            origin: false,
            margins: false,
            autowrap: true,
            insert: false,
            graphics: [false; 2],
            shifted: false,
            custom_tabs: false,
            sync_since: None,
            saved: [unknown; 2],
            last_char: None,
            cpr_queries: 0,
            autowrapped: false,
            repeat: None,
            mouse: 0,
            blind: false,
            edge: usize::MAX,
            spilled: None,
            state: State::Ground,
            utf8: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            params: Vec::new(),
            inter: Vec::new(),
            string: Vec::new(),
            string_kind: 0,
        }
    }

    /// A model that follows the cursor and the modes but not what is drawn, for when
    /// only the cursor is wanted. `line` on it shows nothing.
    pub fn without_content(rows: usize, cols: usize) -> Screen {
        Screen { blind: true, ..Screen::new(rows, cols) }
    }

    /// Tell the model where the terminal's cursor really is (0-based).
    pub fn set_cursor(&mut self, row: usize, col: usize) {
        self.fog();
        self.row = row.min(self.rows - 1);
        self.col = col.min(self.cols - 1);
        self.wrap_pending = false;
        self.anchored = true;
    }

    /// The terminal changed size, or something else drew on it behind our back.
    pub fn resize(&mut self, rows: usize, cols: usize) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let grid = vec![Row::blank(cols); rows];
        self.grids = [grid.clone(), grid];
        self.rows = rows;
        self.cols = cols;
        self.top = 0;
        self.bottom = rows - 1;
        self.col = self.col.min(cols - 1);
        self.wrap_pending = false;
        self.lose_track();
    }

    /// Tell the model which column the cursor is in, when its row is not known.
    pub fn set_column(&mut self, col: usize) {
        self.col = col.min(self.cols - 1);
        self.wrap_pending = false;
    }

    /// The cursor's column, counting a cursor that is waiting to wrap as one past the edge.
    pub fn column(&self) -> usize {
        // With wrapping off the next character goes in the last column again.
        self.col + (self.wrap_pending && self.autowrap) as usize
    }

    /// Nothing is half read: the next byte starts a new character or sequence.
    pub fn at_rest(&self) -> bool {
        self.state == State::Ground && self.utf8_need == 0
    }

    /// Inside the payload of an OSC, DCS or similar string.
    pub fn in_string(&self) -> bool {
        matches!(self.state, State::Osc | State::Str)
    }

    /// Whether a character has wrapped to the next row since this was last asked.
    pub fn take_autowrapped(&mut self) -> bool {
        std::mem::take(&mut self.autowrapped)
    }

    /// The character and count of a repeat that was read and not carried out. Only a model
    /// made `without_content` leaves them, for its owner to write out as characters.
    pub fn take_repeat(&mut self) -> Option<(char, usize)> {
        self.repeat.take()
    }

    /// Where a comparison with a terminal says nothing. Rows count from a scroll region
    /// that the cursor is outside of, a state only restoring the cursor gets to, where
    /// terminals do not agree on what moves it. Or there is a scroll region and no telling
    /// whether the cursor is inside it.
    #[cfg(all(test, feature = "ghostty"))]
    pub fn off_the_map(&self) -> bool {
        let inside = (self.top..=self.bottom).contains(&self.row);
        self.origin && !inside || !self.anchored && !self.region_is_full()
    }

    /// How many times the content has been forgotten.
    #[cfg(all(test, feature = "ghostty"))]
    pub fn forgotten(&self) -> usize {
        self.forgotten
    }

    /// Take note whenever something is drawn in column `edge` or further right.
    pub fn watch_past(&mut self, edge: usize) {
        self.edge = edge;
    }

    /// The row where something was drawn past the watched edge since this was last asked.
    pub fn take_spill(&mut self) -> Option<usize> {
        self.spilled.take()
    }

    /// Characters were pushed to the right on `row`: did any end up past the watched edge?
    fn note_spill(&mut self, row: usize) {
        let line = self.line(row);
        if self.edge < line.used && line.cells[self.edge..line.used].iter().any(|cell| *cell != BLANK) {
            self.spilled = Some(row);
        }
    }

    /// Whether a character is simply written where the cursor is and moves it on: text
    /// wraps at the right edge, and nothing is pushed aside to make room.
    pub fn writes_plainly(&self) -> bool {
        self.autowrap && !self.insert
    }

    pub fn on_alternate_screen(&self) -> bool {
        self.alt
    }

    /// Whether the program has switched on the given mouse mode (9, 1000, 1002, 1003, 1005, 1006, 1015, 1016).
    pub fn mouse_mode(&self, mode: u16) -> bool {
        mouse_bit(mode).is_some_and(|bit| self.mouse & bit != 0)
    }

    /// Erasing fills with a color rather than the default background.
    pub fn erases_in_color(&self) -> bool {
        self.pen.bg != Color::Default
    }

    pub fn size(&self) -> (usize, usize) {
        (self.rows, self.cols)
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    pub fn line(&self, row: usize) -> &Row {
        &self.grids[self.alt as usize][row]
    }

    pub fn line_mut(&mut self, row: usize) -> &mut Row {
        &mut self.grids[self.alt as usize][row]
    }

    pub fn pen(&self) -> Pen {
        self.pen
    }

    pub fn pen_at(&self, id: u32) -> Pen {
        self.pens[id as usize]
    }

    /// Whether it is safe to move the cursor away, redraw some cells and come back.
    pub fn can_patch(&self) -> bool {
        self.state == State::Ground
            && self.utf8_need == 0
            && !self.origin
            && !self.margins
            && !self.insert
            && !self.wrap_pending
            && !self.app_link
            && !self.shifted
            && !self.graphics[0]
            && self.top == 0
            && self.bottom == self.rows - 1
            && self.sync_since.is_none_or(|since| since.elapsed() > SYNC_TIMEOUT)
    }

    // ------------------------------------------------------------ what we know

    /// Forget all content; positions stay as they are.
    fn fog(&mut self) {
        #[cfg(all(test, feature = "ghostty"))]
        {
            self.forgotten += 1;
        }
        if self.blind {
            return;
        }
        for grid in &mut self.grids {
            for row in grid.iter_mut() {
                row.clear();
            }
        }
    }

    /// Forget content and the cursor's row. Row 0 is the one position that is
    /// certain to be at or above wherever the cursor really is.
    fn lose_track(&mut self) {
        self.fog();
        self.row = 0;
        self.anchored = false;
        for saved in &mut self.saved {
            saved.row = 0;
            saved.anchored = false;
        }
    }

    fn region_is_full(&self) -> bool {
        self.top == 0 && self.bottom == self.rows - 1
    }

    /// Vertical motion needs the margins, and without an anchor we cannot say
    /// where they are relative to the cursor.
    fn lost_in_region(&mut self) -> bool {
        if !self.anchored && !self.region_is_full() {
            self.lose_track();
            return true;
        }
        false
    }

    // ------------------------------------------------------------ parser

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            match self.state {
                State::Ground => {
                    if self.utf8_need > 0 {
                        if (0x80..0xc0).contains(&b) {
                            self.utf8[self.utf8_len] = b;
                            self.utf8_len += 1;
                            if self.utf8_len == self.utf8_need {
                                let c = std::str::from_utf8(&self.utf8[..self.utf8_len])
                                    .ok()
                                    .and_then(|s| s.chars().next())
                                    .unwrap_or('\u{fffd}');
                                self.utf8_need = 0;
                                self.print(c);
                            }
                        } else {
                            self.utf8_need = 0;
                            self.print('\u{fffd}');
                            continue; // look at this byte again as a fresh one
                        }
                    } else {
                        match b {
                            0x1b => self.state = State::Esc,
                            0x00..=0x1f | 0x7f => self.execute(b),
                            0x20..=0x7e => {
                                let run = bytes[i..].iter().position(|b| !(0x20..=0x7e).contains(b));
                                let end = i + run.unwrap_or(bytes.len() - i);
                                self.print_ascii(&bytes[i..end]);
                                i = end;
                                continue;
                            }
                            0xc2..=0xf4 => {
                                // Korean, Japanese and Chinese text, with the ASCII in between.
                                let text = if (0xe3..=0xed).contains(&b) { self.print_text(&bytes[i..]) } else { 0 };
                                if text > 0 {
                                    i += text;
                                    continue;
                                }
                                match leading_char(&bytes[i..]) {
                                    // All of it is here, as it nearly always is.
                                    Some((c, len)) => {
                                        self.print(c);
                                        i += len;
                                        continue;
                                    }
                                    None => self.start_utf8(b, 2 + (b >= 0xe0) as usize + (b >= 0xf0) as usize),
                                }
                            }
                            _ => self.print('\u{fffd}'),
                        }
                    }
                }
                State::Esc => match b {
                    0x1b => {}
                    0x18 | 0x1a => self.state = State::Ground,
                    0x00..=0x1f => self.execute(b),
                    b'[' => {
                        self.params.clear();
                        self.inter.clear();
                        self.state = State::Csi;
                    }
                    b']' => {
                        self.string.clear();
                        self.state = State::Osc;
                    }
                    b'P' | b'X' | b'^' | b'_' => {
                        self.string.clear();
                        self.string_kind = b;
                        self.state = State::Str;
                    }
                    0x20..=0x2f => {
                        self.inter.clear();
                        self.inter.push(b);
                        self.state = State::EscInter;
                    }
                    0x30..=0x7e => {
                        self.state = State::Ground;
                        self.esc_dispatch(0, b);
                    }
                    _ => self.state = State::Ground,
                },
                State::EscInter => match b {
                    0x1b => self.state = State::Esc,
                    0x18 | 0x1a => self.state = State::Ground,
                    0x00..=0x1f => self.execute(b),
                    0x20..=0x2f => self.inter.push(b),
                    0x30..=0x7e => {
                        self.state = State::Ground;
                        self.esc_dispatch(self.inter[0], b);
                    }
                    _ => self.state = State::Ground,
                },
                State::Csi => match b {
                    0x1b => self.state = State::Esc,
                    0x18 | 0x1a => self.state = State::Ground,
                    0x00..=0x1f => self.execute(b),
                    0x30..=0x3f => self.params.push(b),
                    0x20..=0x2f => self.inter.push(b),
                    0x40..=0x7e => {
                        self.state = State::Ground;
                        self.csi_dispatch(b);
                    }
                    0x7f => {}
                    _ => self.state = State::Ground,
                },
                State::Osc => match b {
                    0x07 => {
                        self.state = State::Ground;
                        self.osc_dispatch();
                    }
                    0x1b => self.state = State::OscEsc,
                    0x18 | 0x1a => self.state = State::Ground,
                    _ => {
                        if self.string.len() < 8192 {
                            self.string.push(b);
                        }
                    }
                },
                State::OscEsc => {
                    if b == b'\\' {
                        self.state = State::Ground;
                        self.osc_dispatch();
                    } else {
                        self.state = State::Esc;
                        continue;
                    }
                }
                State::Str => match b {
                    0x1b => self.state = State::StrEsc,
                    0x18 | 0x1a => self.state = State::Ground,
                    _ => {
                        if self.string.len() < 32 {
                            self.string.push(b);
                        }
                    }
                },
                State::StrEsc => {
                    if b == b'\\' {
                        self.state = State::Ground;
                        self.string_dispatch();
                    } else {
                        self.state = State::Esc;
                        continue;
                    }
                }
            }
            i += 1;
        }
    }

    fn start_utf8(&mut self, first: u8, need: usize) {
        self.utf8[0] = first;
        self.utf8_len = 1;
        self.utf8_need = need;
    }

    fn execute(&mut self, b: u8) {
        match b {
            0x08 => {
                self.wrap_pending = false;
                self.col = self.col.saturating_sub(1);
            }
            0x09 => self.tab(1),
            0x0a..=0x0c => self.index(),
            0x0d => {
                self.col = 0;
                self.wrap_pending = false;
            }
            0x0e => self.shifted = true,
            0x0f => self.shifted = false,
            _ => {}
        }
    }

    fn tab(&mut self, count: usize) {
        if self.custom_tabs {
            let row = self.row;
            self.line_mut(row).tainted = true;
        }
        for _ in 0..count {
            self.col = ((self.col / 8 + 1) * 8).min(self.cols - 1);
        }
    }

    // ------------------------------------------------------------ drawing

    fn print(&mut self, c: char) {
        let mut c = c;
        if self.graphics[self.shifted as usize] && ('\u{5f}'..='\u{7e}').contains(&c) {
            c = '\u{2592}'; // drawn as a line-drawing glyph, which one doesn't matter here
        }
        if is_width_risky(c) {
            let row = self.row;
            self.line_mut(row).tainted = true;
        }
        let Some(width) = c.width() else { return };
        if width == 0 {
            return;
        }
        if self.wrap_pending {
            self.wrap_pending = false;
            if self.autowrap {
                self.col = 0;
                self.index();
                self.autowrapped = true;
            }
        }
        if width == 2 && self.col == self.cols - 1 {
            if !self.autowrap || self.cols < 2 {
                // Not drawn, but still the character that a repeat goes by.
                self.last_char = Some(c);
                return;
            }
            let (row, col) = (self.row, self.col);
            let cells = &mut self.line_mut(row).cells;
            cells[col] = BLANK;
            repair_around(cells, col, col + 1);
            self.col = 0;
            self.index();
            self.autowrapped = true;
        }

        let (row, col, cols) = (self.row, self.col, self.cols);
        if !self.blind {
            let cell = Cell { ch: c, width: width as u8, pen: self.pen_id, link: if self.app_link { APP_LINK } else { 0 } };
            let insert = self.insert;
            let line = self.line_mut(row);
            line.used = (if insert { line.used + width } else { line.used }).max(col + width).min(cols);
            let cells = &mut line.cells;
            if insert {
                for _ in 0..width {
                    cells.insert(col, BLANK);
                }
                cells.truncate(cols);
            }
            cells[col] = cell;
            if width == 2 {
                cells[col + 1] = Cell { ch: ' ', width: 0, ..cell };
            }
            if insert {
                repair_wide(cells);
                self.note_spill(row);
            } else {
                repair_around(cells, col, col + width);
                if col + width > self.edge {
                    self.spilled = Some(row);
                }
            }
        }

        self.last_char = Some(c);
        self.col += width;
        if self.col >= self.cols {
            self.col = self.cols - 1;
            // Noted even with wrapping off: it counts if wrapping is on by the next character.
            self.wrap_pending = true;
        }
    }

    /// A run of printable ASCII: the same as `print` for each, without the per-character work.
    fn print_ascii(&mut self, run: &[u8]) {
        if self.insert || self.graphics[self.shifted as usize] {
            for &b in run {
                self.print(b as char);
            }
            return;
        }
        let mut run = run;
        while let Some(&last) = run.last() {
            if self.wrap_pending {
                self.wrap_pending = false;
                if self.autowrap {
                    self.col = 0;
                    self.index();
                    self.autowrapped = true;
                }
            }
            let (row, col) = (self.row, self.col);
            let count = run.len().min(self.cols - col);
            if !self.blind {
                let (pen, link) = (self.pen_id, if self.app_link { APP_LINK } else { 0 });
                let line = self.line_mut(row);
                line.used = line.used.max(col + count);
                let cells = &mut line.cells;
                for (cell, &b) in cells[col..col + count].iter_mut().zip(run) {
                    *cell = Cell { ch: b as char, width: 1, pen, link };
                }
                repair_around(cells, col, col + count);
                if col + count > self.edge {
                    self.spilled = Some(row);
                }
            }
            self.col += count;
            if self.col >= self.cols {
                self.col = self.cols - 1;
                // Noted even with wrapping off: it counts if wrapping is on by the next character.
                self.wrap_pending = true;
            }
            run = &run[count..];
            if run.is_empty() {
                self.last_char = Some(last as char);
            }
        }
    }

    /// Text that starts with a `plainly_wide` character, as far as it goes on in those and
    /// in printable ASCII: Korean, Japanese or Chinese, with its spaces and punctuation.
    /// The same as `print` for each character, a row's worth at a time. Returns how many
    /// bytes that was: none in the modes where a character is not simply written where the
    /// cursor is.
    fn print_text(&mut self, bytes: &[u8]) -> usize {
        if self.insert || self.graphics[self.shifted as usize] {
            return 0;
        }
        let cols = self.cols;
        let printable = |b: &u8| (0x20..=0x7e).contains(b);
        let mut at = 0;
        let mut last = None;
        loop {
            let (c, len, width) = match bytes.get(at) {
                Some(&b @ 0x20..=0x7e) => (b as char, 1, 1),
                Some(0xe3..=0xed) => match plainly_wide(&bytes[at..]) {
                    Some(c) => (c, 3, 2),
                    None => break,
                },
                _ => break,
            };
            if self.wrap_pending || self.col + width > cols {
                // At the edge: whether to wrap, and what becomes of the last column, is `print`'s to say.
                self.print(c);
                at += len;
                last = None;
                continue;
            }
            // What fits on the row from here, in one go.
            let (row, col) = (self.row, self.col);
            let mut to = col;
            let (pen, link, edge, blind) = (self.pen_id, if self.app_link { APP_LINK } else { 0 }, self.edge, self.blind);
            let line = &mut self.grids[self.alt as usize][row];
            loop {
                match bytes.get(at) {
                    Some(0x20..=0x7e) if to < cols => {
                        let most = &bytes[at..(at + cols - to).min(bytes.len())];
                        let run = most.iter().position(|b| !printable(b)).unwrap_or(most.len());
                        if !blind {
                            for (cell, &b) in line.cells[to..to + run].iter_mut().zip(most) {
                                *cell = Cell { ch: b as char, width: 1, pen, link };
                            }
                        }
                        last = Some(most[run - 1] as char);
                        at += run;
                        to += run;
                    }
                    Some(0xe3..=0xed) if to + 2 <= cols => {
                        let Some(c) = plainly_wide(&bytes[at..]) else { break };
                        if !blind {
                            line.cells[to] = Cell { ch: c, width: 2, pen, link };
                            line.cells[to + 1] = Cell { ch: ' ', width: 0, pen, link };
                        }
                        last = Some(c);
                        at += 3;
                        to += 2;
                    }
                    _ => break,
                }
            }
            if !blind {
                line.used = line.used.max(to);
                repair_around(&mut line.cells, col, to);
                if to > edge {
                    self.spilled = Some(row);
                }
            }
            self.col = to;
            if self.col >= cols {
                self.col = cols - 1;
                // Noted even with wrapping off: it counts if wrapping is on by the next character.
                self.wrap_pending = true;
            }
        }
        if last.is_some() {
            self.last_char = last;
        }
        at
    }

    fn erase(&mut self, row: usize, from: usize, to: usize) {
        if self.blind {
            return;
        }
        let cols = self.cols;
        let line = self.line_mut(row);
        if from == 0 && to >= cols {
            line.tainted = false;
        }
        // What lies beyond `used` is blank already.
        let to = to.min(line.used);
        if from >= to {
            return;
        }
        line.cells[from..to].fill(BLANK);
        repair_around(&mut line.cells, from, to);
        if to == line.used {
            line.used = from;
        }
    }

    fn scroll_up(&mut self, top: usize, bottom: usize, count: usize) {
        if self.blind {
            return;
        }
        let count = count.min(bottom + 1 - top);
        let region = &mut self.grids[self.alt as usize][top..=bottom];
        region.rotate_left(count);
        let len = region.len();
        for row in &mut region[len - count..] {
            row.clear();
        }
    }

    fn scroll_down(&mut self, top: usize, bottom: usize, count: usize) {
        if self.blind {
            return;
        }
        let count = count.min(bottom + 1 - top);
        let region = &mut self.grids[self.alt as usize][top..=bottom];
        region.rotate_right(count);
        for row in &mut region[..count] {
            row.clear();
        }
    }

    // ------------------------------------------------------------ vertical motion

    fn index(&mut self) {
        self.wrap_pending = false;
        if self.lost_in_region() {
            return;
        }
        if self.row == self.bottom {
            // Reaching the model's last row means the real cursor is there too.
            self.anchored = true;
            self.scroll_up(self.top, self.bottom, 1);
        } else if self.row < self.rows - 1 {
            self.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        if self.lost_in_region() {
            self.wrap_pending = false;
            return;
        }
        // Scrolling leaves a pending wrap as it is; moving up calls it off.
        if self.row != self.top {
            self.wrap_pending = false;
        }
        if self.row == self.top {
            if self.anchored {
                self.scroll_down(self.top, self.bottom, 1);
            } else {
                self.fog();
            }
        } else if self.row > 0 {
            self.row -= 1;
        }
    }

    fn cursor_up(&mut self, count: usize) {
        self.wrap_pending = false;
        if self.lost_in_region() {
            return;
        }
        if self.anchored {
            let limit = if self.row >= self.top { self.top } else { 0 };
            self.row = self.row.saturating_sub(count).max(limit);
        } else if count <= self.row {
            self.row -= count;
        } else {
            // Past the top of what we know: the real cursor may or may not have hit the edge.
            self.fog();
            self.row = 0;
            self.anchored = count >= self.rows - 1;
        }
    }

    fn cursor_down(&mut self, count: usize) {
        self.wrap_pending = false;
        if self.lost_in_region() {
            return;
        }
        if self.anchored {
            let limit = if self.row <= self.bottom { self.bottom } else { self.rows - 1 };
            self.row = (self.row + count).min(limit);
        } else {
            // The real cursor may stop at the bottom edge before ours does.
            self.fog();
            self.row = (self.row + count).min(self.rows - 1);
            self.anchored = self.row == self.rows - 1;
        }
    }

    fn set_row(&mut self, row: usize) {
        self.wrap_pending = false;
        if !self.anchored {
            self.fog();
            self.anchored = true;
        }
        self.row = if self.origin {
            (self.top + row).min(self.bottom)
        } else {
            row.min(self.rows - 1)
        };
    }

    fn save_cursor(&mut self) {
        self.saved[self.alt as usize] = Saved {
            row: self.row,
            col: self.col,
            pen: self.pen,
            anchored: self.anchored,
            wrap_pending: self.wrap_pending,
            origin: self.origin,
            graphics: self.graphics,
            shifted: self.shifted,
        };
    }

    fn restore_cursor(&mut self) {
        let saved = self.saved[self.alt as usize];
        self.col = saved.col.min(self.cols - 1);
        self.wrap_pending = saved.wrap_pending && self.col == self.cols - 1;
        self.origin = saved.origin;
        self.graphics = saved.graphics;
        self.shifted = saved.shifted;
        self.set_pen(saved.pen);
        if !(saved.anchored && self.anchored) {
            self.fog();
            self.anchored = false;
        }
        self.row = saved.row.min(self.rows - 1);
    }

    /// The three ways to the alternate screen. Mode 47 only switches. Mode 1047 clears the
    /// alternate screen on the way out. Mode 1049 saves the cursor and clears the alternate
    /// screen on the way in, even when that is where it already is, and restores the cursor
    /// on the way out, whichever screen it was on.
    fn switch_screen(&mut self, to_alt: bool, mode: u16) {
        let erase_all = |screen: &mut Screen| {
            for row in 0..screen.rows {
                screen.erase(row, 0, screen.cols);
            }
        };
        if to_alt {
            if mode == 1049 {
                self.save_cursor();
                if self.alt {
                    // Clearing the screen the cursor is on calls off its wrap, here as below.
                    self.wrap_pending = false;
                }
                self.alt = true;
                erase_all(self);
            }
            self.alt = true;
        } else {
            if mode == 1047 && self.alt {
                erase_all(self);
                self.wrap_pending = false;
            }
            self.alt = false;
            if mode == 1049 {
                self.restore_cursor();
            }
        }
    }

    fn set_pen(&mut self, pen: Pen) {
        if pen == self.pen {
            return;
        }
        self.pen = pen;
        if self.blind {
            return;
        }
        // A program uses a handful of pens over and over, most often going back to the
        // one before: looking at that, then through the latest ones, is quicker than hashing.
        let before = std::mem::replace(&mut self.pen_before, self.pen_id);
        if self.pens[before as usize] == pen {
            self.pen_id = before;
            return;
        }
        let recent = self.pens.len().saturating_sub(8);
        if let Some(found) = self.pens[recent..].iter().position(|known| *known == pen) {
            self.pen_id = (recent + found) as u32;
            return;
        }
        self.pen_id = match self.pen_ids.get(&pen) {
            Some(id) => *id,
            None => {
                self.pens.push(pen);
                let id = (self.pens.len() - 1) as u32;
                self.pen_ids.insert(pen, id);
                id
            }
        };
    }

    // ------------------------------------------------------------ dispatch

    fn esc_dispatch(&mut self, inter: u8, fin: u8) {
        match (inter, fin) {
            (0, b'7') => self.save_cursor(),
            (0, b'8') => self.restore_cursor(),
            (0, b'D') => self.index(),
            (0, b'E') => {
                self.col = 0;
                self.index();
            }
            (0, b'M') => self.reverse_index(),
            (0, b'H') => self.custom_tabs = true,
            (0, b'c') => {
                // Full reset clears the display and homes the cursor.
                let queries = self.cpr_queries;
                *self = Screen::new(self.rows, self.cols);
                self.cpr_queries = queries;
                self.anchored = true;
                for saved in &mut self.saved {
                    saved.anchored = true;
                }
            }
            (0, b'=' | b'>' | b'\\' | b'Z' | b'N' | b'O') => {}
            (b'(', _) => self.graphics[0] = fin == b'0',
            (b')', _) => self.graphics[1] = fin == b'0',
            (b'*' | b'+' | b'-' | b'.' | b'/' | b' ' | b'%', _) => {}
            _ => self.lose_track(),
        }
    }

    fn csi_dispatch(&mut self, fin: u8) {
        let mut raw = std::mem::take(&mut self.params);
        let (private, body) = match raw.first() {
            Some(&b) if (0x3c..=0x3f).contains(&b) => (b, &raw[1..]),
            _ => (0, &raw[..]),
        };
        let params = Params::parse(body);
        let arg = |i: usize, default: usize| match params.get(i).and_then(|p| p.first()) {
            Some(&v) if v != 0 => v as usize,
            _ => default,
        };
        let inter = self.inter.first().copied().unwrap_or(0);
        let (row, col, rows, cols) = (self.row, self.col, self.rows, self.cols);

        match (private, inter, fin) {
            (0, 0, b'A') => self.cursor_up(arg(0, 1)),
            (0, 0, b'B' | b'e') => self.cursor_down(arg(0, 1)),
            (0, 0, b'C' | b'a') => {
                self.col = (col + arg(0, 1)).min(cols - 1);
                self.wrap_pending = false;
            }
            (0, 0, b'D') => {
                self.col = col.saturating_sub(arg(0, 1));
                self.wrap_pending = false;
            }
            (0, 0, b'E') => {
                self.cursor_down(arg(0, 1));
                self.col = 0;
            }
            (0, 0, b'F') => {
                self.cursor_up(arg(0, 1));
                self.col = 0;
            }
            (0, 0, b'G' | b'`') => {
                self.col = (arg(0, 1) - 1).min(cols - 1);
                self.wrap_pending = false;
            }
            (0, 0, b'H' | b'f') => {
                self.set_row(arg(0, 1) - 1);
                self.col = (arg(1, 1) - 1).min(cols - 1);
            }
            (0, 0, b'd') => self.set_row(arg(0, 1) - 1),
            (0, 0, b'I') => self.tab(arg(0, 1)),
            (0, 0, b'Z') => {
                for _ in 0..arg(0, 1) {
                    self.col = self.col.saturating_sub(1) / 8 * 8;
                }
                self.wrap_pending = false;
            }
            (0 | b'?', 0, b'J') => match arg(0, 0) {
                // Erasing, like inserting and deleting below, calls off a pending wrap: the
                // cursor is in the last column, which is erased with the rest.
                0 => {
                    self.wrap_pending = false;
                    self.erase(row, col, cols);
                    for r in row + 1..rows {
                        self.erase(r, 0, cols);
                    }
                }
                1 => {
                    self.wrap_pending = false;
                    for r in 0..row {
                        self.erase(r, 0, cols);
                    }
                    self.erase(row, 0, col + 1);
                }
                2 => {
                    self.wrap_pending = false;
                    for r in 0..rows {
                        self.erase(r, 0, cols);
                    }
                }
                _ => {}
            },
            (0 | b'?', 0, b'K') => {
                let (from, to) = match arg(0, 0) {
                    0 => (col, cols),
                    1 => (0, col + 1),
                    2 => (0, cols),
                    _ => (0, 0),
                };
                if to > 0 {
                    self.wrap_pending = false;
                    self.erase(row, from, to);
                }
            }
            (0, 0, b'L' | b'M') => {
                // Outside the scroll region nothing happens, not even the carriage return.
                let inside = (self.top..=self.bottom).contains(&row);
                if !self.anchored {
                    self.fog();
                } else if inside {
                    if fin == b'L' {
                        self.scroll_down(row, self.bottom, arg(0, 1));
                    } else {
                        self.scroll_up(row, self.bottom, arg(0, 1));
                    }
                }
                if inside || !self.anchored {
                    self.wrap_pending = false;
                    self.col = 0;
                }
            }
            (0, 0, b'S') => {
                if self.anchored {
                    self.scroll_up(self.top, self.bottom, arg(0, 1));
                } else {
                    self.fog();
                }
            }
            (0, 0, b'T') if params.len() <= 1 => {
                if self.anchored {
                    self.scroll_down(self.top, self.bottom, arg(0, 1));
                } else {
                    self.fog();
                }
            }
            (0, 0, b'P' | b'@') if self.blind => self.wrap_pending = false,
            (0, 0, b'P') => {
                self.wrap_pending = false;
                let count = arg(0, 1).min(cols - col);
                let cells = &mut self.line_mut(row).cells;
                if cells[col].width == 0 && col > 0 {
                    // Starting in the middle of a wide character, which goes whole.
                    cells[col - 1] = BLANK;
                    cells[col] = BLANK;
                }
                cells.drain(col..col + count);
                cells.resize(cols, BLANK);
                repair_wide(cells);
            }
            (0, 0, b'@') => {
                self.wrap_pending = false;
                let count = arg(0, 1).min(cols - col);
                let line = self.line_mut(row);
                line.used = (line.used + count).min(cols);
                let cells = &mut line.cells;
                for _ in 0..count {
                    cells.insert(col, BLANK);
                }
                cells.truncate(cols);
                repair_wide(cells);
                self.note_spill(row);
            }
            (0, 0, b'X') => {
                self.wrap_pending = false;
                self.erase(row, col, col + arg(0, 1));
            }
            (0, 0, b'b') => {
                if let Some(c) = self.last_char {
                    let count = arg(0, 1).min(rows * cols);
                    // Not in the line-drawing set, where the character is not what was sent.
                    if self.blind && !self.graphics[self.shifted as usize] {
                        self.repeat = Some((c, count));
                    } else {
                        for _ in 0..count {
                            self.print(c);
                        }
                    }
                }
            }
            (0, 0, b'm') => self.sgr(&params),
            (0, 0, b'r') => {
                let top = arg(0, 1) - 1;
                let bottom = arg(1, rows) - 1;
                if top < bottom && bottom < rows {
                    self.top = top;
                    self.bottom = bottom;
                    self.col = 0;
                    self.set_row(0);
                }
            }
            (0, 0, b's') if body.is_empty() => self.save_cursor(),
            (0, 0, b'u') if body.is_empty() => self.restore_cursor(),
            (0, 0, b'h' | b'l') => {
                if params.iter().any(|p| p.first() == Some(&4)) {
                    self.insert = fin == b'h';
                }
            }
            (0, 0, b'n') => {
                if arg(0, 0) == 6 {
                    self.cpr_queries += 1;
                }
            }
            (0, 0, b'g') => self.custom_tabs = true,
            (0, 0, b'c' | b't' | b'q' | b'i' | b'x' | b's' | b'u' | b'T') => {}
            (b'?', 0, b'h' | b'l') => {
                for p in params.iter() {
                    self.private_mode(p.first().copied().unwrap_or(0), fin == b'h');
                }
            }
            (b'?', 0, b'r') if params.iter().any(|p| matches!(p.first(), Some(6 | 47 | 69 | 1047 | 1049))) => {
                self.lose_track()
            }
            (b'?' | b'>' | b'=' | b'<', _, _) => {}
            (0, b'!', b'p') => {
                // Soft reset: modes back to defaults, cursor and content untouched.
                self.set_pen(Pen::default());
                self.insert = false;
                self.origin = false;
                self.graphics = [false; 2];
                self.shifted = false;
                self.top = 0;
                self.bottom = rows - 1;
                self.saved[self.alt as usize] = Saved::home(true);
            }
            (0, b' ', b'q') | (0, b'$', b'p') | (0, b'"', b'q' | b'p') => {}
            _ => self.lose_track(),
        }
        self.inter.clear();
        // Hand the buffer back for the next sequence rather than allocating one each time.
        raw.clear();
        self.params = raw;
    }

    fn private_mode(&mut self, mode: u16, on: bool) {
        match mode {
            6 => {
                self.origin = on;
                self.col = 0;
                self.set_row(0);
            }
            7 => self.autowrap = on,
            69 => self.margins = on,
            47 | 1047 | 1049 => self.switch_screen(on, mode),
            1048 => {
                if on {
                    self.save_cursor()
                } else {
                    self.restore_cursor()
                }
            }
            2026 => self.sync_since = on.then(Instant::now),
            3 => self.lose_track(),
            _ => {
                if let Some(bit) = mouse_bit(mode) {
                    self.mouse = if on { self.mouse | bit } else { self.mouse & !bit };
                }
            }
        }
    }

    fn sgr(&mut self, params: &Params) {
        let mut pen = self.pen;
        let mut i = 0;
        while i < params.len() {
            let p = params.get(i).unwrap_or(&[]);
            let code = p.first().copied().unwrap_or(0);
            match code {
                0 => pen = Pen::default(),
                1 => pen.flags |= BOLD,
                2 => pen.flags |= DIM,
                3 => pen.flags |= ITALIC,
                4 => pen.underline = p.get(1).map_or(1, |&style| style.min(5) as u8),
                5 | 6 => pen.flags |= BLINK,
                7 => pen.flags |= INVERSE,
                8 => pen.flags |= HIDDEN,
                9 => pen.flags |= STRIKE,
                21 => pen.underline = 2,
                22 => pen.flags &= !(BOLD | DIM),
                23 => pen.flags &= !ITALIC,
                24 => pen.underline = 0,
                25 => pen.flags &= !BLINK,
                27 => pen.flags &= !INVERSE,
                28 => pen.flags &= !HIDDEN,
                29 => pen.flags &= !STRIKE,
                30..=37 => pen.fg = Color::Basic((code - 30) as u8),
                39 => pen.fg = Color::Default,
                40..=47 => pen.bg = Color::Basic((code - 40) as u8),
                49 => pen.bg = Color::Default,
                53 => pen.flags |= OVERLINE,
                55 => pen.flags &= !OVERLINE,
                59 => pen.ul = Color::Default,
                90..=97 => pen.fg = Color::Basic((code - 90 + 8) as u8),
                100..=107 => pen.bg = Color::Basic((code - 100 + 8) as u8),
                38 | 48 | 58 => {
                    // Either "38:2::r:g:b" in one parameter or "38;2;r;g;b" spread over several.
                    let mut spread = [0u16; 4];
                    let spec: &[u16] = if p.len() > 1 {
                        &p[1..]
                    } else {
                        let first = |index: usize| params.get(index).and_then(|q| q.first()).copied().unwrap_or(0);
                        let following = params.len() - (i + 1);
                        // An unknown kind of color swallows the rest, as terminals do.
                        let (used, kept) = match first(i + 1) {
                            5 if following > 0 => (2.min(following), 2.min(following)),
                            2 if following > 0 => (4.min(following), 4.min(following)),
                            _ => (following, 0),
                        };
                        for (k, slot) in spread.iter_mut().enumerate().take(kept) {
                            *slot = first(i + 1 + k);
                        }
                        i += used;
                        &spread[..kept]
                    };
                    let color = match spec {
                        [5, n, ..] => Some(Color::Indexed(*n as u8)),
                        [2, r, g, b] => Some(Color::Rgb(*r as u8, *g as u8, *b as u8)),
                        [2, _, r, g, b, ..] => Some(Color::Rgb(*r as u8, *g as u8, *b as u8)),
                        _ => None,
                    };
                    if let Some(color) = color {
                        match code {
                            38 => pen.fg = color,
                            48 => pen.bg = color,
                            _ => pen.ul = color,
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.set_pen(pen);
    }

    fn osc_dispatch(&mut self) {
        let text = std::mem::take(&mut self.string);
        let mut parts = text.splitn(2, |&b| b == b';');
        let number = parts.next().unwrap_or(&[]);
        let rest = parts.next().unwrap_or(&[]);
        match number {
            b"8" => {
                let uri = rest.splitn(2, |&b| b == b';').nth(1).unwrap_or(&[]);
                self.app_link = !uri.is_empty();
            }
            // Inline images move the cursor by an amount we cannot compute.
            b"1337" if rest.starts_with(b"File=") => self.lose_track(),
            _ => {}
        }
    }

    fn string_dispatch(&mut self) {
        let head = std::mem::take(&mut self.string);
        let draws_image = match self.string_kind {
            // Kitty graphics.
            b'_' => head.first() == Some(&b'G'),
            // Sixel: a DCS whose final byte is 'q' with no intermediates.
            b'P' => head
                .iter()
                .find(|b| !(0x30..=0x3f).contains(*b))
                .is_some_and(|&b| b == b'q'),
            _ => false,
        };
        if draws_image {
            self.lose_track();
        }
    }
}

/// The multi-byte character `bytes` starts with and its length, if all of it is there
/// and well formed.
pub fn leading_char(bytes: &[u8]) -> Option<(char, usize)> {
    let first = *bytes.first()?;
    let more = |at: usize| bytes.get(at).filter(|b| (0x80..0xc0).contains(*b)).map(|b| (b & 0x3f) as u32);
    let (code, len) = match first {
        0xc2..=0xdf => ((first as u32 & 0x1f) << 6 | more(1)?, 2),
        0xe0..=0xef => ((first as u32 & 0x0f) << 12 | more(1)? << 6 | more(2)?, 3),
        0xf0..=0xf4 => ((first as u32 & 0x07) << 18 | more(1)? << 12 | more(2)? << 6 | more(3)?, 4),
        _ => return None,
    };
    // Not a longer spelling of a character that has a shorter one.
    if code < [0x80, 0x800, 0x10000][len - 2] {
        return None;
    }
    Some((char::from_u32(code)?, len))
}

/// The character `bytes` starts with, if it is one that every terminal draws two columns
/// wide and nothing else is to be said about: a Hangul syllable, a kana letter or a Chinese
/// character. That is nearly all of the wide text there is, told without looking anything up.
#[inline]
pub fn plainly_wide(bytes: &[u8]) -> Option<char> {
    let &[first @ 0xe3..=0xed, second @ 0x80..=0xbf, third @ 0x80..=0xbf, ..] = bytes else { return None };
    let code = (first as u32 & 0x0f) << 12 | (second as u32 & 0x3f) << 6 | (third as u32 & 0x3f);
    match code {
        0x3041..=0x3096 | 0x30a1..=0x30fa | 0x4e00..=0x9fff | 0xac00..=0xd7a3 => char::from_u32(code),
        _ => None,
    }
}

fn mouse_bit(mode: u16) -> Option<u8> {
    [9, 1000, 1002, 1003, 1005, 1006, 1015, 1016].iter().position(|&m| m == mode).map(|i| 1 << i)
}

/// Characters that some terminals draw one cell wide and others two, or that
/// merge with their neighbours into a single glyph.
fn is_width_risky(c: char) -> bool {
    matches!(c,
        '\u{200b}'..='\u{200f}'      // zero-width space, joiners, direction marks
        | '\u{20e3}'                 // combining keycap
        | '\u{fe00}'..='\u{fe0f}'    // variation selectors
        | '\u{fffd}'
        | '\u{1f1e6}'..='\u{1f1ff}'  // regional indicators (flags)
        | '\u{1f3fb}'..='\u{1f3ff}'  // skin tone modifiers
        | '\u{e0000}'..='\u{e0fff}'  // tags and more variation selectors
    )
}

/// After the cells `from..to` were overwritten: blank the half of a wide character
/// left just outside them. What `repair_wide` does, for when only that range changed.
fn repair_around(cells: &mut [Cell], from: usize, to: usize) {
    if from > 0 && cells[from - 1].width == 2 && cells[from].width != 0 {
        cells[from - 1] = BLANK;
    }
    if to < cells.len() && cells[to].width == 0 && cells[to - 1].width != 2 {
        cells[to] = BLANK;
    }
}

/// Blank out any half of a wide character that lost its other half.
fn repair_wide(cells: &mut [Cell]) {
    for i in 0..cells.len() {
        let orphan_head = cells[i].width == 2 && cells.get(i + 1).is_none_or(|next| next.width != 0);
        let orphan_tail = cells[i].width == 0 && (i == 0 || cells[i - 1].width != 2);
        if orphan_head || orphan_tail {
            cells[i] = BLANK;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn text(screen: &Screen, row: usize) -> String {
        let line: String = screen.line(row).cells.iter().filter(|c| c.width != 0).map(|c| c.ch).collect();
        line.trim_end().to_string()
    }

    fn anchored(rows: usize, cols: usize) -> Screen {
        let mut screen = Screen::new(rows, cols);
        screen.set_cursor(0, 0);
        screen
    }

    /// Feed the same output to our model and to the vt100 crate, comparing what each
    /// shows after every step. Ours gets it a byte at a time, so that a sequence split
    /// across reads is handled the same as a whole one.
    pub fn assert_matches_vt100<S: AsRef<[u8]>>(steps: &[S], rows: usize, cols: usize) {
        let mut ours = anchored(rows, cols);
        let mut theirs = vt100::Parser::new(rows as u16, cols as u16, 0);
        for (n, step) in steps.iter().enumerate() {
            for byte in step.as_ref() {
                ours.feed(&[*byte]);
            }
            theirs.process(step.as_ref());
            assert!(ours.anchored, "lost track at step {n}");
            let expect: Vec<String> = theirs.screen().rows(0, cols as u16).map(|r| r.trim_end().to_string()).collect();
            for (row, want) in expect.iter().enumerate() {
                assert_eq!(&text(&ours, row), want, "row {row} differs after step {n}");
            }
            // vt100 reports a cursor waiting to wrap as one column past the edge.
            let (row, col) = theirs.screen().cursor_position();
            let ours_at = (ours.row, ours.column());
            assert_eq!(ours_at, (row as usize, col as usize), "cursor differs after step {n}");
        }
        #[cfg(feature = "ghostty")]
        assert_matches_ghostty(steps, rows, cols);
    }

    /// The pen as Ghostty would describe it.
    #[cfg(feature = "ghostty")]
    fn style_of(pen: Pen) -> ghostty_vt::style::Style {
        use ghostty_vt::style::{PaletteIndex, RgbColor, StyleColor, Underline};
        let color = |color: Color| match color {
            Color::Default => StyleColor::None,
            Color::Basic(n) | Color::Indexed(n) => StyleColor::Palette(PaletteIndex(n)),
            Color::Rgb(r, g, b) => StyleColor::Rgb(RgbColor { r, g, b }),
        };
        ghostty_vt::style::Style {
            fg_color: color(pen.fg),
            bg_color: color(pen.bg),
            underline_color: color(pen.ul),
            bold: pen.flags & BOLD != 0,
            italic: pen.flags & ITALIC != 0,
            faint: pen.flags & DIM != 0,
            blink: pen.flags & BLINK != 0,
            inverse: pen.flags & INVERSE != 0,
            invisible: pen.flags & HIDDEN != 0,
            strikethrough: pen.flags & STRIKE != 0,
            overline: pen.flags & OVERLINE != 0,
            underline: [Underline::None, Underline::Single, Underline::Double, Underline::Curly, Underline::Dotted, Underline::Dashed]
                [pen.underline as usize],
        }
    }

    /// Our model must show what Ghostty's terminal shows: the same characters in the same
    /// cells, drawn in the same style, and the cursor in the same place.
    #[cfg(feature = "ghostty")]
    pub fn assert_same_as_ghostty(ours: &Screen, theirs: &crate::ghostty::Ghostty, at: &str) {
        let (rows, cols) = theirs.size();
        for row in 0..rows {
            assert_eq!(text(ours, row), theirs.text(row), "row {row}: {at}");
            for col in 0..cols {
                let (mine, shown) = (ours.line(row).cells[col], theirs.cell(row, col));
                assert_eq!(mine.width, shown.width, "width at row {row} column {col}: {at}");
                if shown.written {
                    assert_eq!(style_of(ours.pen_at(mine.pen)), shown.style, "style at row {row} column {col}: {at}");
                }
            }
        }
        assert_eq!((ours.row, ours.column()), theirs.cursor(), "cursor: {at}");
    }

    #[cfg(feature = "ghostty")]
    pub fn assert_matches_ghostty<S: AsRef<[u8]>>(steps: &[S], rows: usize, cols: usize) {
        let mut ours = anchored(rows, cols);
        let mut theirs = crate::ghostty::Ghostty::new(rows, cols);
        let forgotten = ours.forgotten;
        for (n, step) in steps.iter().enumerate() {
            ours.feed(step.as_ref());
            theirs.feed(step.as_ref());
            if !ours.anchored || ours.forgotten > forgotten || ours.off_the_map() {
                // Something the model does not know: it says so rather than guess, and
                // there is nothing to compare until both start again. The same for a
                // cursor restored to outside the scroll region that its rows count from,
                // where terminals go different ways.
                ours = anchored(rows, cols);
                theirs = crate::ghostty::Ghostty::new(rows, cols);
                continue;
            }
            assert_same_as_ghostty(&ours, &theirs, &format!("after step {n} ({:?})", String::from_utf8_lossy(step.as_ref())));
        }
    }

    /// A long jumble of text and controls, the same for the same seed.
    #[cfg(feature = "ghostty")]
    pub fn jumble(seed: u64, len: usize) -> Vec<u8> {
        jumble_with(seed, len, &[])
    }

    /// The same, with `more` among the pieces it is made of.
    pub fn jumble_with(seed: u64, len: usize, more: &[&str]) -> Vec<u8> {
        let mut state = seed;
        let mut next = move |n: u64| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) % n
        };
        let pieces: &[&str] = &[
            "\r", "\n", "\r\n", "\x08", "\t", " ", "hello", "The quick brown fox jumps over the lazy dog", "\u{d55c}\u{ae00}",
            "a\u{0301}", "\u{1f600}", "\x1b[K", "\x1b[1K", "\x1b[2K", "\x1b[J", "\x1b[2J", "\x1b[m", "\x1b[1;31;44m", "\x1b[38;5;196m",
            "\x1b[48;2;1;2;3m", "\x1b[32m", "\x1b[104m", "\x1b[@", "\x1b[2P", "\x1b[5X", "\x1b[L", "\x1b[M", "\x1b7", "\x1b8", "\x1bM",
            "\x1b[?7l", "\x1b[?7h", "\x1b[?1049h", "\x1b[?1049l", "\x1b[?47h", "\x1b[?47l", "\x1b[?1047h", "\x1b[?1047l", "\x1b[?1048h", "\x1b[?1048l", "\x1b[3;8r", "\x1b[r", "\x1b[3b", "\x1b]0;title\x07",
            "\x1b]8;;http://x.example/\x1b\\link\x1b]8;;\x1b\\", "\x1b[?25l", "\x1b[?25h", "\x1b[?2026h", "\x1b[6n", "\x1b[A", "\x1b[3B",
            "\x1b[10C", "\x1b[C", "\x1b[4D", "\x1b[G", "\x1b[H", "\x1b[;5H", "\x1b[99999999999999999999G", "\x1b[?6h",
            "\x1b[?6l", "\x1b]2;cut\x18", "\x1b[>4;2m", "\x1b[1;40H", "\x1b[1;41H", "\x1b[1;2H",
        ];
        let pieces = [pieces, more].concat();
        let mut out = Vec::new();
        while out.len() < len {
            match next(8) {
                0 => out.extend(format!("\x1b[{};{}H", next(14), next(45)).bytes()),
                1 => out.extend(format!("\x1b[{}G", next(45)).bytes()),
                2 => out.extend((0..1 + next(60)).map(|_| b'a' + next(26) as u8)),
                3 => out.extend("\u{ac00}".repeat(1 + next(30) as usize).bytes()),
                _ => out.extend(pieces[next(pieces.len() as u64) as usize].bytes()),
            }
        }
        out
    }

    #[test]
    #[cfg(feature = "ghostty")]
    fn ghostty_agrees_where_the_vt100_crate_differs_from_terminals() {
        // Backspace with a wrap pending, the last column with wrapping off, the cursor on
        // entering and leaving the alternate screen, and insert mode.
        assert_matches_ghostty(&["0123456789\x08x", "\r\nabcdefghij\x08\x08yz"], 4, 10);
        assert_matches_ghostty(&["\x1b[?7l0123456789abc", "\x1b[?7h!\r\nnext"], 4, 10);
        assert_matches_ghostty(&["ab\r\ncd", "\x1b[?1049h", "x", "\x1b[?1049l", "y"], 4, 10);
        assert_matches_ghostty(&["abcdef\x1b[1;3H\x1b[4hXY", "\x1b[4l12", "\x1b[2;1H\u{d55c}\u{ae00}\x1b[2;2H\x1b[4hz"], 4, 10);
        assert_matches_ghostty(&["\x1b[1;9H\u{d55c}\x1b[1;10H\u{ae00}", "\x1b[3;1H\u{d55c}\u{ae00}\u{d55c}\x1b[3;2Hab"], 4, 10);
        // Deleting from the middle of a wide character, and a repeat of one that was not drawn.
        assert_matches_ghostty(&["\u{d55c}\u{ae00}\u{d55c}\x1b[1;2H\x1b[2P", "\x1b[2;1H\u{d55c}\u{ae00}\u{d55c}\u{ae00}\x1b[2;4H\x1b[2P"], 4, 10);
        assert_matches_ghostty(&["\x1b[?7lab\x1b[1;10H\u{d55c}", "\x1b[2b", "\x1b[?7h\x1b[2b"], 4, 10);
        // The three ways to the alternate screen: what is still there on coming back.
        assert_matches_ghostty(&["one\x1b[?47h", "two\x1b[?47l", "\x1b[?47h", "\x1b[?1047l", "\x1b[?1047h", "three\x1b[?47l\x1b[?1047h"], 4, 10);
        assert_matches_ghostty(&["one\x1b[?1049h", "two\x1b[?1049h", "three\x1b[?47l", "\x1b[?47h", "\x1b[?1049l", "\x1b[?1049l"], 4, 10);
        // Lines inserted outside the scroll region: nothing moves, the cursor included.
        assert_matches_ghostty(&["\x1b[2;3r\x1b[4;5Hab", "\x1b[L", "c", "\x1b[2;5H\x1b[Ld"], 4, 10);
    }

    #[test]
    #[cfg(feature = "ghostty")]
    fn ghostty_agrees_on_what_is_done_with_a_wrap_pending() {
        let done = [
            "\x1b[K", "\x1b[1K", "\x1b[2K", "\x1b[J", "\x1b[1J", "\x1b[2J", "\x1b[X", "\x1b[P", "\x1b[@", "\x1b[m", "\x1b[A", "\x1b[B", "\x1b[C",
            "\x1b[D", "\t", "\x1b7\x1b8", "\x1b[s\x1b[u", "\x1b[?25l", "\x1b[4h", "\x1b[L", "\x1b[M", "\x1b[S", "\x1b[T", "\x1b[2b", "\x1b[?6l",
            "\x1b[1;4r", "\x1b]0;t\x07", "\x1b[?7h", "\x1bM", "\x1b[H\x1b[9G0\x1bM", "\x1b[d", "\x1b[2d", "a\u{301}", "\x1b[?47h", "\x1b[?1047h",
            "\x1b[?1047h\x1b[?1047l", "\x1b[?1049h", "\x1b[?1049h\x1b[?1049h", "\x1b[?1049h\x1b[?1049l", "\x1b[?1049l",
        ];
        for done in done {
            assert_matches_ghostty(&["\r\n0123456789".to_string(), done.to_string(), "x".to_string()], 4, 10);
        }
    }

    #[test]
    #[cfg(feature = "ghostty")]
    fn ghostty_agrees_on_anything() {
        for seed in 1..=48 {
            let stream = jumble(seed, 6000);
            let steps: Vec<&[u8]> = stream.chunks(40).collect();
            assert_matches_ghostty(&steps, 12, 40);
        }
    }

    #[test]
    #[cfg(feature = "ghostty")]
    fn ghostty_agrees_on_replayed_captures() {
        let Ok(dir) = std::env::var("PTYOPT_CAPTURES") else { return };
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) == Some("raw") {
                let bytes = std::fs::read(&path).unwrap();
                let steps: Vec<&[u8]> = bytes.chunks(97).collect();
                assert_matches_ghostty(&steps, 50, 80);
            }
        }
    }

    #[test]
    fn plain_text_wraps_and_scrolls_like_a_terminal() {
        let lines: Vec<String> = (0..40).map(|i| format!("line {i} {}\r\n", "x".repeat(i * 3))).collect();
        assert_matches_vt100(&lines, 10, 40);
    }

    #[test]
    fn cursor_moves_erases_and_regions_match() {
        assert_matches_vt100(
            &[
                "\x1b[2J\x1b[H",
                "top\r\nsecond\r\nthird\r\nfourth\r\nfifth",
                "\x1b[2;3Hxx\x1b[K",
                "\x1b[3;1H\x1b[2Kgone",
                "\x1b[5;10Hfar\x1b[1K",
                // vt100 leaves the cursor at the region's top after setting margins;
                // terminals home it. Position explicitly so both agree.
                "\x1b[2;4r\x1b[4;1H",
                "a\nb\nc\nd",
                "\x1b[2;1H\x1bM\x1bMtop of region",
                "\x1b[r\x1b[8;1Hbelow",
                "\x1b[3;1H\x1b[2Lins",
                "\x1b[1;1H\x1b[Mdel",
                "\x1b[6;6Habcdef\x1b[4D\x1b[2P\x1b[1@Z",
                "\x1b[7;1Hwide\u{d55c}\u{ae00}!\x1b[3D\x1b[X",
                "\x1b[9;1H12345\x1b[2S",
                "\x1b[1T",
                "\x1b7\x1b[1;20Hsaved\x1b8back",
                "\x1b[1;1H\x1bM\x1bMup",
                "\x1b[99B\ndown\n!",
                "\x1b[5;28Hwraps at the edge\x1b[1J",
                "\x1b[10;29H\u{d55c}\u{ae00}\x1b[0J",
                "\x1b[4;4H\x1b[2C\x1b[3A\x1b[1Bline\x1b[7G\x1b[2dvpa",
                "\tt\tt",
            ],
            10,
            30,
        );
    }

    #[test]
    fn index_and_next_line_escapes_scroll_like_a_line_feed() {
        // vt100 implements none of these, so compare against their plain equivalents.
        let mut escapes = anchored(3, 20);
        escapes.feed(b"a\x1bDb\x1bEc\x1bDd\x1b[2Fe\x1b[Ef");
        let mut feeds = anchored(3, 20);
        feeds.feed(b"a\nb\r\nc\nd\x1b[2A\re\x1b[1B\rf");
        for row in 0..3 {
            assert_eq!(text(&escapes, row), text(&feeds, row));
        }
        assert_eq!(escapes.cursor(), feeds.cursor());

        let mut tabs = anchored(3, 40);
        tabs.feed(b"\tt\tt\x1b[2Z\x1b[Ix");
        assert_eq!(text(&tabs, 0), format!("{0}t{1}x", " ".repeat(8), " ".repeat(7)));
    }

    #[test]
    fn repeat_matches_printing_the_character_again() {
        let mut repeated = anchored(4, 20);
        repeated.feed(b"ab-\x1b[5b|");
        let mut typed = anchored(4, 20);
        typed.feed(b"ab------|");
        assert_eq!((text(&repeated, 0), repeated.cursor()), (text(&typed, 0), typed.cursor()));
    }

    #[test]
    fn alternate_screen_keeps_the_main_one() {
        assert_matches_vt100(&["main text\r\nmore", "\x1b[?1049h\x1b[2J\x1b[Halt only\x1b[5;5Hx", "\x1b[?1049l!"], 8, 20);
    }

    #[test]
    fn sgr_round_trips_through_the_pen() {
        let mut screen = anchored(4, 40);
        screen.feed(b"\x1b[1;3;4:3;38;5;196;48;2;1;2;3;58:2::9:8:7mA\x1b[22;24;39;92mB\x1b[0mC");
        let pens: Vec<String> = (0..3)
            .map(|i| {
                let mut out = Vec::new();
                screen.pen_at(screen.line(0).cells[i].pen).write_sgr(&mut out);
                String::from_utf8(out).unwrap()
            })
            .collect();
        assert_eq!(pens[0], "\x1b[0;1;3;4:3;38;5;196;48;2;1;2;3;58:2::9:8:7m");
        assert_eq!(pens[1], "\x1b[0;3;92;48;2;1;2;3;58:2::9:8:7m");
        assert_eq!(pens[2], "\x1b[0m");
    }

    #[test]
    fn unanchored_model_forgets_rather_than_guesses() {
        let mut screen = Screen::new(10, 40);
        screen.feed(b"one\r\ntwo\r\nthree");
        assert_eq!((text(&screen, 0), screen.cursor()), ("one".into(), (2, 5)));

        // Moving up within what we have seen is fine.
        screen.feed(b"\x1b[2A");
        assert_eq!((text(&screen, 0), screen.cursor().0), ("one".into(), 0));

        // Moving above it: the real cursor may have gone further than ours can.
        screen.feed(b"\x1b[1A");
        assert_eq!((text(&screen, 0), text(&screen, 1), screen.cursor().0), ("".into(), "".into(), 0));

        // A relative move down may be cut short by the real bottom edge.
        screen.feed(b"a\r\nb\x1b[1Bc");
        assert_eq!((text(&screen, 0), text(&screen, 2)), ("".into(), " c".into()));

        // An absolute position makes rows exact again, but old content was never placed.
        screen.feed(b"\x1b[5;1Hfive");
        assert!(screen.anchored);
        assert_eq!((text(&screen, 2), text(&screen, 4)), ("".into(), "five".into()));
    }

    #[test]
    fn resize_and_unknown_sequences_lose_track() {
        let mut screen = anchored(10, 40);
        screen.feed(b"\x1b[5;1Hhello");
        screen.resize(12, 50);
        assert_eq!((screen.cursor().0, screen.anchored, text(&screen, 4)), (0, false, "".into()));

        let mut screen = anchored(10, 40);
        screen.feed(b"\x1b[5;1Hhello\x1b[1;1;2;2;3;3$v");
        assert_eq!((screen.cursor().0, screen.anchored, text(&screen, 4)), (0, false, "".into()));
    }

    #[test]
    fn half_a_wide_character_is_never_left_behind() {
        // A wide character in the last two columns, then another that does not fit in
        // the last one: that column is blanked for the wrap, taking the first with it.
        let mut screen = anchored(4, 10);
        screen.feed("\x1b[1;9H\u{d55c}\x1b[1;10H\u{ae00}".as_bytes());
        assert_eq!(text(&screen, 0), "");
        assert_eq!(text(&screen, 1), "\u{ae00}");
        // Overwriting either half with ordinary text removes the other.
        screen.feed("\x1b[3;1H\u{d55c}\u{ae00}\u{d55c}\x1b[3;2Hab".as_bytes());
        assert_eq!(text(&screen, 2), " ab \u{d55c}");
    }

    #[test]
    fn plainly_wide_characters_are_wide_and_nothing_else() {
        for c in ('\u{3000}'..='\u{ffff}').chain(['a', '\u{e9}', '\u{2500}', '\u{1f600}']) {
            let mut bytes = [0; 4];
            let quick = plainly_wide(c.encode_utf8(&mut bytes).as_bytes());
            assert!(quick.is_none() || quick == Some(c) && c.width() == Some(2) && !is_width_risky(c), "{c:?}");
        }
        assert_eq!(plainly_wide("\u{d55c}\u{ae00}".as_bytes()), Some('\u{d55c}'));
        // Cut short, or not a character at all.
        assert_eq!(plainly_wide(&"\u{d55c}".as_bytes()[..2]), None);
        assert_eq!(plainly_wide(b"\xed\xa0\x80"), None);
        // A run of them: across the edge and over what was there.
        let run = "\u{d55c}\u{ae00}\u{3042}\u{4e2d}".repeat(4);
        assert_matches_vt100(&[run.as_str(), "\x1b[1;2H", &run[..9], "\x1b[2;4Hab\x1b[2;2H", &run[..6], "\x1b[3;10H", &run[..12]], 5, 11);
        // With wrapping off, inserted, and repeated (where the vt100 crate goes its own way).
        #[cfg(feature = "ghostty")]
        assert_matches_ghostty(&["\x1b[?7l", run.as_str(), "\x1b[3b\x1b[?7h", &run[..6], "\x1b[4h\x1b[1;2H", &run[..9], "\x1b[4l\x1b[3b"], 5, 11);
    }

    #[test]
    fn text_reads_the_same_whole_or_a_byte_at_a_time() {
        let stream = "plain words that run past the edge of a narrow screen, \u{d55c}\u{ae00}\u{c774} \u{c11e}\u{c778} \u{bb38}\u{c7a5}\r\n\
            \x1b[32mgreen\x1b[0m \x1b[?7lno wrapping here, so the last column is written over and over\x1b[?7h\r\n\
            \x1b[4hinserted\x1b[4l\x1b[2;3Hover\x1b(0lqqk\x1b(B done";
        let mut whole = anchored(8, 20);
        whole.feed(stream.as_bytes());
        let mut split = anchored(8, 20);
        for byte in stream.as_bytes() {
            split.feed(&[*byte]);
        }
        assert_eq!(whole.cursor(), split.cursor());
        assert_eq!(whole.column(), split.column());
        for row in 0..8 {
            assert!(whole.line(row).cells == split.line(row).cells, "row {row}: {:?} / {:?}", text(&whole, row), text(&split, row));
        }
    }

    #[test]
    fn width_risky_characters_taint_their_row() {
        let mut screen = anchored(4, 40);
        screen.feed("ok \u{d55c}\u{ae00} \u{1f680}\r\n\u{2714}\u{fe0f} done".as_bytes());
        assert!(!screen.line(0).tainted);
        assert!(screen.line(1).tainted);
        screen.feed(b"\x1b[2K");
        assert!(!screen.line(1).tainted);
    }

    #[test]
    fn patching_waits_for_a_safe_moment() {
        let mut screen = anchored(4, 40);
        assert!(screen.can_patch());
        for (bytes, safe) in [
            (&b"\x1b[3"[..], false),
            (b"8m", true),
            (b"\xed\x95", false),
            (b"\x9c", true),
            (b"\x1b]8;;https://example.com\x07", false),
            (b"\x1b]8;;\x07", true),
            (b"\x1b[?2026h", false),
            (b"\x1b[?2026l", true),
            (b"\x1b[2;3r", false),
            (b"\x1b[r", true),
        ] {
            screen.feed(bytes);
            assert_eq!(screen.can_patch(), safe, "after {bytes:?}");
        }
    }
}
