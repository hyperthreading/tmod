//! Ghostty's terminal emulation (libghostty-vt) as a second opinion in the tests: what a
//! real terminal's own code makes of the same bytes. Only built with `--features ghostty`.

use ghostty_vt::screen::{CellContentTag, CellWide};
use ghostty_vt::style::{Style, StyleColor};
use ghostty_vt::terminal::{Mode, Point, PointCoordinate};
use ghostty_vt::{Terminal, TerminalOptions};

pub struct Ghostty {
    terminal: Terminal,
    rows: usize,
    cols: usize,
}

/// What one cell of the screen shows.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Shown {
    /// A space where nothing was written.
    pub ch: char,
    /// 1 or 2; 0 for the second half of a wide character.
    pub width: u8,
    /// Whether anything was written here, a space included.
    pub written: bool,
    /// How what was written is drawn.
    pub style: Style,
    /// The background of a cell with nothing written in it.
    pub ground: StyleColor,
}

impl Ghostty {
    pub fn new(rows: usize, cols: usize) -> Ghostty {
        let options = TerminalOptions { cols: cols as u16, rows: rows as u16, max_scrollback: 0 };
        Ghostty { terminal: Terminal::new(options).expect("a terminal"), rows, cols }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
    }

    pub fn size(&self) -> (usize, usize) {
        (self.rows, self.cols)
    }

    /// Row and column, the column one past the edge while a wrap is pending.
    pub fn cursor(&self) -> (usize, usize) {
        // With wrapping off Ghostty still notes that the last column was written, but
        // the next character goes in that column again: nothing is pending.
        let pending = self.terminal.is_cursor_pending_wrap().unwrap() && self.terminal.mode(Mode::WRAPAROUND).unwrap();
        (self.terminal.cursor_y().unwrap() as usize, self.terminal.cursor_x().unwrap() as usize + pending as usize)
    }

    pub fn cell(&self, row: usize, col: usize) -> Shown {
        let at = self.terminal.grid_ref(Point::Active(PointCoordinate { x: col as u16, y: row as u32 })).unwrap();
        let cell = at.cell().unwrap();
        let written = cell.has_text().unwrap();
        let style = at.style().unwrap();
        let ground = match cell.content_tag().unwrap() {
            _ if written => StyleColor::None,
            CellContentTag::BgColorPalette => StyleColor::Palette(cell.bg_color_palette().unwrap()),
            CellContentTag::BgColorRgb => StyleColor::Rgb(cell.bg_color_rgb().unwrap()),
            // An empty cell can carry a style too: only its background shows.
            _ => style.bg_color,
        };
        Shown {
            ch: char::from_u32(cell.codepoint().unwrap()).filter(|_| written).unwrap_or(' '),
            width: match cell.wide().unwrap() {
                CellWide::Wide => 2,
                CellWide::SpacerTail => 0,
                _ => 1,
            },
            written,
            style: if written { style } else { Style::default() },
            ground,
        }
    }

    /// The row as text, without the blanks at its end.
    pub fn text(&self, row: usize) -> String {
        let line: String = (0..self.cols).map(|col| self.cell(row, col)).filter(|c| c.width != 0).map(|c| c.ch).collect();
        line.trim_end().to_string()
    }
}
