//! Draw the program's screen in the middle of a wider terminal.
//!
//! The program believes the terminal is `width` columns wide. To show its screen `left`
//! columns in, everything that places the cursor by column has to be moved over. Listing
//! every such sequence would leave the display wrong whenever one was forgotten, so two
//! models of the screen are kept instead. `inner` reads what the program wrote and says
//! where the program's cursor is. The outer one, shared with the URL linker, reads what
//! the terminal was actually sent and says where the terminal's cursor is. After every
//! character and control sequence the two are compared, and if the terminal's cursor is
//! not `left` columns to the right of the program's, it is put there.
//!
//! A sequence neither model understands is taken by both to leave the column alone, so it
//! passes through as it does without centering, and the next carriage return or cursor
//! address puts things right again.
//!
//! A few things are rewritten rather than corrected afterwards:
//!
//! * cursor addresses, so that the cursor never visits the wrong place;
//! * text that reaches the program's right edge, which the terminal would let run on into
//!   the margin: the line break the program expects is made here;
//! * erasing a line in a background color, which would paint the margins too;
//! * characters pushed past the program's right edge by an insertion, which a terminal
//!   that wide would have dropped: they are erased as soon as the model shows them there;
//! * rectangular area operations, which name columns without moving the cursor.

use crate::screen::Screen;
use std::io::Write;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

/// A cursor position request the terminal has not answered after this long never will be.
const REPORT_WAIT: Duration = Duration::from_secs(3);

pub struct Center {
    inner: Screen,
    left: usize,
    width: usize,
    /// The character or control sequence being read, not yet sent on.
    held: Vec<u8>,
    /// The margin changed and the terminal has not been brought in line with it yet.
    moved: bool,
    clear_due: bool,
    /// Cursor position requests seen, how many have been answered, and when the last was made.
    asked: u32,
    answered: u32,
    asked_at: Instant,
}

/// The length of the control character or `CSI` sequence `bytes` starts with, if it is
/// all there and has nothing unusual inside it; otherwise 0.
fn whole_piece(bytes: &[u8]) -> usize {
    match bytes {
        [0x00..=0x1a | 0x1c..=0x1f | 0x7f, ..] => 1,
        [0x1b, b'[', rest @ ..] => {
            let body = rest.iter().position(|b| !(0x20..=0x3f).contains(b)).unwrap_or(rest.len());
            match rest.get(body) {
                Some(0x40..=0x7e) => body + 3,
                _ => 0,
            }
        }
        _ => 0,
    }
}

/// Move the terminal's cursor to a column (0-based) of its row.
fn send_column(col: usize, outer: &mut Screen, out: &mut Vec<u8>) {
    let mut buf = [0u8; 32];
    let mut rest = &mut buf[..];
    let _ = write!(rest, "\x1b[{}G", col + 1);
    let used = 32 - rest.len();
    send(&buf[..used], outer, out);
}

/// Append to the terminal's stream, keeping the model of the terminal up to date.
fn send(bytes: &[u8], outer: &mut Screen, out: &mut Vec<u8>) {
    out.extend_from_slice(bytes);
    outer.feed(bytes);
}

impl Center {
    pub fn new(rows: usize, width: usize, left: usize) -> Center {
        Center {
            inner: Screen::without_content(rows, width),
            left,
            width: width.max(1),
            held: Vec::new(),
            moved: false,
            clear_due: false,
            asked: 0,
            answered: 0,
            asked_at: Instant::now(),
        }
    }

    pub fn left(&self) -> usize {
        self.left
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// The screen as the program sees it.
    pub fn inner(&self) -> &Screen {
        &self.inner
    }

    /// The program starts with the cursor in this column of its own screen.
    pub fn start_at(&mut self, col: usize) {
        self.inner.set_column(col);
    }

    /// The terminal or the program's share of it changed size. Returns whether the
    /// program's screen is now drawn somewhere else.
    pub fn resize(&mut self, rows: usize, width: usize, left: usize, outer: &mut Screen, out: &mut Vec<u8>) -> bool {
        let moved = left != self.left;
        self.inner.resize(rows, width);
        self.width = width.max(1);
        self.left = left;
        self.moved = true;
        self.settle(moved, outer, out);
        moved
    }

    /// After the margin changed: clear what was drawn at the old position and put the
    /// cursor at the new one. Waits while the terminal is in the middle of a string,
    /// which anything written now would become part of.
    fn settle(&mut self, clear: bool, outer: &mut Screen, out: &mut Vec<u8>) {
        if !self.moved || !outer.at_rest() {
            self.clear_due |= clear;
            return;
        }
        // On the alternate screen the old picture would never be drawn over. On the
        // main screen it is history, which is the user's, and stays.
        if (clear || self.clear_due) && self.inner.on_alternate_screen() {
            send(b"\x1b[2J", outer, out);
        }
        self.moved = false;
        self.clear_due = false;
        self.pin(outer, out);
    }

    /// How many cursor position reports the program is still waiting for.
    pub fn reports_due(&mut self) -> u32 {
        if self.asked_at.elapsed() > REPORT_WAIT {
            self.answered = self.asked;
        }
        self.asked - self.answered
    }

    pub fn reports_answered(&mut self, count: u32) {
        self.answered = (self.answered + count).min(self.asked);
    }

    /// Translate what the program wrote into what the terminal should get.
    pub fn feed(&mut self, bytes: &[u8], outer: &mut Screen, out: &mut Vec<u8>) {
        let mut at = 0;
        while at < bytes.len() {
            // Most of what a program writes is text that stays on its row, and such a
            // stretch comes out the same sent whole as sent a character at a time.
            if !self.moved && self.inner.at_rest() && self.in_step(outer) {
                let run = self.plain_run(&bytes[at..]);
                if run > 0 {
                    self.pass_text(&bytes[at..at + run], outer, out);
                    at += run;
                    continue;
                }
            }
            // A whole control sequence, which is nearly all of them, needs no putting together.
            if self.held.is_empty() && self.inner.at_rest() {
                let len = whole_piece(&bytes[at..]);
                if len > 0 {
                    let piece = &bytes[at..at + len];
                    self.inner.feed(piece);
                    self.pass(piece, outer, out);
                    at += len;
                    continue;
                }
            }
            let byte = bytes[at];
            at += 1;
            self.held.push(byte);
            self.inner.feed(&[byte]);
            if self.inner.in_string() {
                // Titles, clipboard data and images: possibly huge, never rewritten.
                send(&self.held, outer, out);
                self.held.clear();
            } else if self.inner.at_rest() {
                let piece = std::mem::take(&mut self.held);
                self.pass(&piece, outer, out);
                self.held = piece;
                self.held.clear();
            }
        }
    }

    /// Whether the terminal's cursor is where the program's is, as it is after every `pin`.
    /// Text is only sent on in bulk from there; from anywhere else it goes a character
    /// at a time, and the first one puts the cursor right.
    fn in_step(&self, outer: &Screen) -> bool {
        self.left == 0 || outer.column() == self.left + self.inner.column()
    }

    /// How many of the leading bytes are whole characters that fit on the cursor's row
    /// without reaching past the program's right edge. Anything that needs a closer look
    /// (a control, a character of uncertain width, one cut off by the end of `bytes`)
    /// ends the run.
    fn plain_run(&self, bytes: &[u8]) -> usize {
        // With no margin nothing is rewritten, and where the text wraps is `inner`'s business.
        let mut room = if self.left == 0 { usize::MAX } else { self.width.saturating_sub(self.inner.column()) };
        let mut at = 0;
        while at < bytes.len() && room > 0 {
            let first = bytes[at];
            if (0x20..=0x7e).contains(&first) {
                at += 1;
                room -= 1;
                continue;
            }
            let len = match first {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => break,
            };
            let Some(c) = bytes.get(at..at + len).and_then(|b| std::str::from_utf8(b).ok()).and_then(|s| s.chars().next())
            else {
                break;
            };
            match c.width() {
                Some(width @ 1..=2) if width <= room => {
                    at += len;
                    room -= width;
                }
                _ => break,
            }
        }
        at
    }

    /// Send on text found by `plain_run`.
    fn pass_text(&mut self, run: &[u8], outer: &mut Screen, out: &mut Vec<u8>) {
        self.inner.feed(run);
        if self.left == 0 {
            // A wrap seen here must not be acted on once there is a margin.
            self.inner.take_autowrapped();
            outer.watch_past(usize::MAX);
            send(run, outer, out);
            return;
        }
        outer.watch_past(self.left + self.width);
        send(run, outer, out);
        if let Some(row) = outer.take_spill() {
            self.wipe_margin(row, outer, out);
        }
        self.pin(outer, out);
    }

    /// Send on one complete character or control sequence, which `inner` has already read.
    fn pass(&mut self, piece: &[u8], outer: &mut Screen, out: &mut Vec<u8>) {
        let wrapped = self.inner.take_autowrapped();
        if self.inner.cpr_queries != self.asked {
            self.asked = self.inner.cpr_queries;
            self.asked_at = Instant::now();
        }
        self.settle(false, outer, out);
        if self.left == 0 {
            outer.watch_past(usize::MAX);
            send(piece, outer, out);
            self.settle(false, outer, out);
            return;
        }
        outer.watch_past(self.left + self.width);
        match piece[0] {
            0x1b => match self.rewrite(piece) {
                Some(moved) => send(&moved, outer, out),
                None => send(piece, outer, out),
            },
            0x00..=0x1f | 0x7f => send(piece, outer, out),
            _ => {
                if wrapped {
                    // The program's terminal would have wrapped; the real one has room to spare.
                    send(b"\n", outer, out);
                    send_column(self.left, outer, out);
                }
                send(piece, outer, out);
            }
        }
        // For a margin that changed in the middle of a string this piece has just ended.
        self.settle(false, outer, out);
        if let Some(row) = outer.take_spill() {
            self.wipe_margin(row, outer, out);
        }
        self.pin(outer, out);
    }

    /// Something ended up to the right of the program's screen on `row`, where the program's
    /// own terminal has no columns. Erase it, in the default background. `pin` puts the
    /// cursor back afterwards.
    fn wipe_margin(&self, row: usize, outer: &mut Screen, out: &mut Vec<u8>) {
        if row != outer.cursor().0 {
            return; // getting to another row and back is not worth the risk
        }
        let pen = outer.pen();
        let colored = outer.erases_in_color();
        let mut wipe = Vec::new();
        if colored {
            wipe.extend_from_slice(b"\x1b[49m");
        }
        wipe.extend_from_slice(format!("\x1b[{}G\x1b[K", self.left + self.width + 1).as_bytes());
        if colored {
            pen.write_background(&mut wipe);
        }
        send(&wipe, outer, out);
    }

    /// Put the terminal's cursor where the program's is, if it is anywhere else.
    pub fn pin(&mut self, outer: &mut Screen, out: &mut Vec<u8>) {
        let want = self.left + self.inner.column();
        if outer.column() != want {
            send_column(want, outer, out);
        }
    }

    /// The same control sequence with its columns moved `left` over, for those that name columns.
    fn rewrite(&self, piece: &[u8]) -> Option<Vec<u8>> {
        let body = piece.strip_prefix(b"\x1b[")?;
        let (&last, rest) = body.split_last()?;
        let split = rest.iter().position(|b| !(b.is_ascii_digit() || *b == b';')).unwrap_or(rest.len());
        let (params, inter) = rest.split_at(split);

        if inter.is_empty() && last == b'K' && self.inner.erases_in_color() {
            return self.erase_in_line(params);
        }

        // Which parameters are columns (true: one that defaults to the right edge), and
        // how many parameters the sequence may have.
        let (columns, most): (&[(usize, bool)], usize) = match (inter, last) {
            (b"", b'H' | b'f') => (&[(1, false)], 2),
            (b"", b'G' | b'`') => (&[(0, false)], 1),
            (b"$", b'x') => (&[(2, false), (4, true)], 5),
            (b"$", b'z' | b'{') => (&[(1, false), (3, true)], 4),
            (b"$", b'r' | b't') => (&[(1, false), (3, true)], usize::MAX),
            (b"$", b'v') => (&[(1, false), (3, true), (6, false)], 8),
            _ => return None,
        };
        let mut fields: Vec<String> =
            std::str::from_utf8(params).ok()?.split(';').map(str::to_string).collect();
        if fields.len() > most {
            return None;
        }
        for &(index, right_edge) in columns {
            if fields.len() <= index {
                fields.resize(index + 1, String::new());
            }
            let column = match fields[index].parse::<usize>() {
                Ok(n) if n > 0 => n.min(self.width),
                _ if right_edge => self.width,
                _ => 1,
            };
            fields[index] = (self.left + column).to_string();
        }
        let mut moved = b"\x1b[".to_vec();
        moved.extend_from_slice(fields.join(";").as_bytes());
        moved.extend_from_slice(inter);
        moved.push(last);
        Some(moved)
    }

    /// Erase part of the row without touching the margins. `pin` puts the cursor back after.
    fn erase_in_line(&self, params: &[u8]) -> Option<Vec<u8>> {
        let (_, col) = self.inner.cursor();
        let waiting_to_wrap = self.inner.column() > col;
        let erase = match params {
            // With the cursor past the last column there is nothing to its right.
            b"" | b"0" if waiting_to_wrap => String::new(),
            b"" | b"0" => format!("\x1b[{}X", self.width - col),
            b"1" => format!("\x1b[{}G\x1b[{}X", self.left + 1, col + 1),
            b"2" => format!("\x1b[{}G\x1b[{}X", self.left + 1, self.width),
            _ => return None,
        };
        Some(erase.into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: usize = 12;
    const WIDTH: usize = 40;
    const REAL: usize = 120;
    const LEFT: usize = 40;

    /// What the terminal is sent for `steps`, each step given to the centerer in pieces of `chunk` bytes.
    fn centered<S: AsRef<[u8]>>(steps: &[S], chunk: usize) -> Vec<Vec<u8>> {
        let mut center = Center::new(ROWS, WIDTH, LEFT);
        let mut outer = Screen::new(ROWS, REAL);
        outer.set_cursor(0, 0);
        let mut first = Vec::new();
        center.pin(&mut outer, &mut first);
        let mut outs = vec![first];
        for step in steps {
            let mut out = Vec::new();
            for piece in step.as_ref().chunks(chunk) {
                center.feed(piece, &mut outer, &mut out);
            }
            outs.push(out);
        }
        outs
    }

    fn one<S: AsRef<[u8]>>(step: S) -> String {
        String::from_utf8(centered(&[step], usize::MAX).concat()).unwrap()
    }

    /// A terminal `WIDTH` wide showing the program's own output and one `REAL` wide showing
    /// ours must agree after every step: same cells `LEFT` columns over, nothing in the margins.
    fn assert_same_picture<S: AsRef<[u8]>>(steps: &[S], chunk: usize) {
        let outs = centered(steps, chunk);
        let mut narrow = vt100::Parser::new(ROWS as u16, WIDTH as u16, 0);
        let mut wide = vt100::Parser::new(ROWS as u16, REAL as u16, 0);
        wide.process(&outs[0]);
        for (n, step) in steps.iter().enumerate() {
            narrow.process(step.as_ref());
            wide.process(&outs[n + 1]);
            let at = format!("step {n} ({:?}), chunk {chunk}", String::from_utf8_lossy(step.as_ref()));
            for row in 0..ROWS as u16 {
                for col in 0..REAL as u16 {
                    let ours = wide.screen().cell(row, col).unwrap();
                    if (LEFT..LEFT + WIDTH).contains(&(col as usize)) {
                        let theirs = narrow.screen().cell(row, col - LEFT as u16).unwrap();
                        assert_eq!(ours, theirs, "row {row} column {col}: {at}");
                    } else {
                        assert!(!ours.has_contents(), "row {row} column {col} in the margin: {at}");
                        assert_eq!(ours.bgcolor(), vt100::Color::Default, "margin painted at row {row}: {at}");
                    }
                }
            }
            let (row, col) = narrow.screen().cursor_position();
            assert_eq!(wide.screen().cursor_position(), (row, col + LEFT as u16), "cursor: {at}");
        }
    }

    fn assert_same_picture_however_split<S: AsRef<[u8]>>(steps: &[S]) {
        for chunk in [usize::MAX, 1, 3, 7] {
            assert_same_picture(steps, chunk);
        }
        assert_eq!(centered(steps, 1).concat(), centered(steps, usize::MAX).concat());
    }

    #[test]
    fn text_is_put_right_from_wherever_the_cursor_is() {
        // Nothing has put the terminal's cursor at the margin yet: the first character
        // lands where the cursor happens to be, and the rest must not follow it there.
        let mut center = Center::new(ROWS, WIDTH, LEFT);
        let mut outer = Screen::new(ROWS, REAL);
        outer.set_cursor(0, 0);
        let mut out = Vec::new();
        center.feed(b"abc", &mut outer, &mut out);
        assert_eq!(String::from_utf8_lossy(&out), format!("a\x1b[{}Gbc", LEFT + 2));
    }

    #[test]
    fn lines_start_at_the_margin() {
        assert_eq!(one("ab\r\ncd"), "\x1b[41Gab\r\x1b[41G\ncd");
        assert_same_picture_however_split(&["one\r\ntwo\r\n", "  three\r\n\r\nfour", "\rFOUR!\r\n"]);
    }

    #[test]
    fn cursor_addresses_are_moved_over() {
        assert_eq!(one("\x1b[5;10Hx\x1b[3Gy\x1b[Hz\x1b[;7fw\x1b[`"), "\x1b[41G\x1b[5;50Hx\x1b[43Gy\x1b[;41Hz\x1b[;47fw\x1b[41`");
        // Past the program's right edge is its last column, not the terminal's.
        assert_eq!(one("\x1b[2;999H"), "\x1b[41G\x1b[2;80H");
    }

    #[test]
    fn cursor_moves_and_edits_match_a_narrow_terminal() {
        assert_same_picture_however_split(&[
            "\x1b[2J\x1b[H",
            "top\r\nsecond\r\nthird\r\nfourth\r\nfifth",
            "\x1b[2;3Hxx\x1b[K",
            "\x1b[3;1H\x1b[2Kgone",
            "\x1b[5;10Hfar\x1b[1K",
            "\x1b[999D<",
            "\x1b[999C>",
            "\x1b[6;1H\x08\x08[",
            "\x1b[7;20Habc\x1b[5D\x1b[2C!",
            "\x1b[8;1H\ta\tb\x1b[2Ic\x1b[Zd",
            "\x1b[9;5Hsave\x1b7\x1b[1;30Haway\x1b8back",
            "\x1b[2;4r\x1b[4;1H",
            "a\nb\nc\nd",
            "\x1b[r\x1b[10;1H",
            "\x1b[3;1H\x1b[2Lins",
            "\x1b[1;1H\x1b[Mdel",
            "\x1b[6;6Habcdef\x1b[4D\x1b[2P\x1b[1@Z",
            "\x1b[11;1Hwide\u{d55c}\u{ae00}!\x1b[3D\x1b[X",
            "\x1b[2S\x1b[1T",
            "\x1b[4;4H\x1b[2C\x1b[3A\x1b[1Bline\x1b[7G\x1b[2dvpa",
            "\x1b[?1049h\x1b[2J\x1b[Halt\x1b[5;5Hx",
            "\x1b[?1049l!",
            "\x1b[12;1H\x1b[1;31mred\x1b[0m \x1b[4mul\x1b[0m\r\nscrolled",
        ]);
    }

    #[test]
    fn text_wraps_at_the_programs_edge_not_the_terminals() {
        let long: String = (0..150).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        assert_same_picture_however_split(&[
            long.as_str(),
            "\r\n",
            &"\u{d55c}".repeat(30),
            "\x1b[1;38H12\u{ae00}3",
            "\x1b[2;40Hx\x1b[3;40Hz\r\nnext",
            &format!("\x1b[12;1H{long}"),
        ]);
        // A terminal steps back from the last column to the one before it (the vt100 crate
        // does not): the cursor was one past the program's edge, so one step is not enough.
        assert_eq!(one("\x1b[2;40Hx\x08y"), "\x1b[41G\x1b[2;80Hx\x08\x1b[79Gy");
        // With wrapping switched off the last column is overwritten in place (again unlike
        // the vt100 crate, which drops what does not fit).
        assert_eq!(one("\x1b[?7l\x1b[2;39Habc"), "\x1b[41G\x1b[?7l\x1b[2;79Hab\x1b[80Gc\x1b[80G");
    }

    #[test]
    fn colored_line_erase_stays_inside_the_margins() {
        assert_same_picture_however_split(&[
            "\x1b[44m\x1b[2;5Hbar\x1b[K",
            "\x1b[4;10Hmid\x1b[1K",
            "\x1b[6;10Hall\x1b[2K",
            "\x1b[8;1H0123456789012345678901234567890123456789\x1b[K",
            "\x1b[0m\x1b[9;3Hplain\x1b[K\x1b[2K",
        ]);
        // A plain erase is passed on as it is.
        assert_eq!(one("\x1b[K\x1b[2K"), "\x1b[41G\x1b[K\x1b[2K");
    }

    #[test]
    fn characters_pushed_out_of_the_screen_are_erased() {
        let full = "0123456789".repeat(4);
        assert_same_picture_however_split(&[
            format!("\x1b[3;1H{full}\x1b[3;1H\x1b[5@"),
            "new".to_string(),
            // In a color: the margin stays plain, and the color is still on afterwards.
            format!("\x1b[5;1H{full}\x1b[5;11H\x1b[1;45m\x1b[3@"),
            "abc\x1b[0m".to_string(),
            // A wide character pushed half way out is dropped whole.
            format!("\x1b[7;1H{}\u{d55c}\x1b[7;1H\x1b[1@", &full[..38]),
            // Short rows push nothing out.
            "\x1b[9;1Hshort\x1b[9;1H\x1b[20@".to_string(),
        ]);
        assert_eq!(one(format!("{full}\r\x1b[2@")), format!("\x1b[41G{full}\r\x1b[41G\x1b[2@\x1b[81G\x1b[K\x1b[41G"));
        assert_eq!(one("short\r\x1b[2@"), "\x1b[41Gshort\r\x1b[41G\x1b[2@");

        // Insert mode, which the vt100 crate does not have: check our own picture of the terminal.
        let mut center = Center::new(ROWS, WIDTH, LEFT);
        let mut outer = Screen::new(ROWS, REAL);
        outer.set_cursor(0, 0);
        let mut out = Vec::new();
        center.pin(&mut outer, &mut out);
        center.feed(format!("{full}\r\x1b[4hINSERTED\x1b[4l").as_bytes(), &mut outer, &mut out);
        let row = crate::screen::tests::text(&outer, 0);
        assert_eq!(row, format!("{}INSERTED{}", " ".repeat(LEFT), &full[..32]));
        assert_eq!(center.inner().cursor(), (0, 8));
        assert_eq!(outer.cursor(), (0, LEFT + 8));
    }

    #[test]
    fn rectangle_operations_name_shifted_columns() {
        assert_eq!(one("\x1b[88;2;3;4;5$x"), "\x1b[41G\x1b[88;2;43;4;45$x");
        assert_eq!(one("\x1b[2$z"), "\x1b[41G\x1b[2;41;;80$z");
        assert_eq!(one("\x1b[1;1;2;999;7$r"), "\x1b[41G\x1b[1;41;2;80;7$r");
        assert_eq!(one("\x1b[1;2;3;4;1;5;6;1$v"), "\x1b[41G\x1b[1;42;3;44;1;5;46;1$v");
    }

    #[test]
    fn strings_and_unknown_sequences_pass_through() {
        let osc = "\x1b]8;;https://example.com/x\x1b\\link\x1b]8;;\x1b\\\x1b]52;c;aGVsbG8=\x07\x1b]0;title\x07";
        assert_eq!(one(osc), format!("\x1b[41G{osc}"));
        let other = "\x1b[?2026h\x1b[?25l\x1b[38;5;196m\x1b[>1u\x1b[c\x1b[6n\x1bP+q544e\x1b\\\x1b_Gf=24;AAAA\x1b\\\x1b[?2026l";
        assert_eq!(one(other), format!("\x1b[41G{other}"));
        // A string cut off by a new sequence: the new sequence is still seen.
        assert_eq!(one("\x1b]0;tit\x1b[3;4Hx"), "\x1b[41G\x1b]0;tit\x1b[3;44Hx");
    }

    #[test]
    fn nothing_changes_while_there_is_no_margin() {
        let stream = "a\r\n\x1b[5;10Hx\x1b[44m\x1b[K\t\x08y\x1b[999Dz".repeat(3) + &"w".repeat(100);
        let mut center = Center::new(ROWS, WIDTH, 0);
        let mut outer = Screen::new(ROWS, WIDTH);
        let mut out = Vec::new();
        center.pin(&mut outer, &mut out);
        for piece in stream.as_bytes().chunks(5) {
            center.feed(piece, &mut outer, &mut out);
        }
        assert_eq!(String::from_utf8(out).unwrap(), stream);
    }

    #[test]
    fn a_new_margin_takes_effect_at_once() {
        let mut center = Center::new(ROWS, WIDTH, 0);
        let mut outer = Screen::new(ROWS, WIDTH);
        let mut out = Vec::new();
        center.feed(b"abc", &mut outer, &mut out);
        outer.resize(ROWS, REAL);
        out.clear();
        assert!(center.resize(ROWS, WIDTH, LEFT, &mut outer, &mut out));
        center.feed(b"\rd", &mut outer, &mut out);
        assert_eq!(String::from_utf8_lossy(&out), "\x1b[44G\r\x1b[41Gd");

        // On the alternate screen the picture at the old position is cleared away.
        center.feed(b"\x1b[?1049h\x1b[H", &mut outer, &mut out);
        out.clear();
        assert!(center.resize(ROWS, WIDTH, LEFT - 10, &mut outer, &mut out));
        assert_eq!(String::from_utf8_lossy(&out), "\x1b[2J\x1b[31G");
        assert!(!center.resize(ROWS + 1, WIDTH, LEFT - 10, &mut outer, &mut out));
    }

    #[test]
    fn a_new_margin_waits_for_the_end_of_a_string() {
        let mut center = Center::new(ROWS, WIDTH, LEFT);
        let mut outer = Screen::new(ROWS, REAL);
        let mut out = Vec::new();
        center.feed(b"\x1b[?1049h\x1b[Hab\x1b]0;half a ti", &mut outer, &mut out);
        out.clear();
        center.resize(ROWS, WIDTH, LEFT + 10, &mut outer, &mut out);
        assert!(out.is_empty());
        center.feed(b"tle\x07c", &mut outer, &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "tle\x07\x1b[2J\x1b[53Gc");
    }

    #[test]
    fn cursor_reports_are_expected_only_after_a_request() {
        let mut center = Center::new(ROWS, WIDTH, LEFT);
        let mut outer = Screen::new(ROWS, REAL);
        let mut out = Vec::new();
        assert_eq!(center.reports_due(), 0);
        center.feed(b"\x1b[6n\x1b[6n", &mut outer, &mut out);
        assert_eq!(center.reports_due(), 2);
        center.reports_answered(1);
        assert_eq!(center.reports_due(), 1);
        center.reports_answered(5);
        assert_eq!(center.reports_due(), 0);
    }

    /// How fast output gets through: `cargo test --release throughput -- --ignored --nocapture`.
    /// With `PTYOPT_CAPTURES=dir`, recorded output of real programs is measured too.
    #[test]
    #[ignore]
    fn throughput() {
        let (rows, width, real) = (50usize, 100usize, 200usize);
        let left = (real - width) / 2;
        let mut loads: Vec<(String, Vec<u8>)> = vec![
            ("colored words".into(), "\x1b[32mhello world\x1b[0m ".repeat(5).into_bytes()),
            ("plain text".into(), "The quick brown fox jumps over the lazy dog, again and again. ".repeat(2).into_bytes()),
            ("korean text".into(), "\u{d55c}\u{ae00} \u{bb38}\u{c7a5}\u{c744} \u{acc4}\u{c18d} \u{cd9c}\u{b825}\u{d569}\u{b2c8}\u{b2e4}. ".repeat(4).into_bytes()),
        ];
        for (_, line) in &mut loads {
            line.extend_from_slice(b"\r\n");
            *line = line.repeat(8 * 1024 * 1024 / line.len());
        }
        if let Ok(dir) = std::env::var("PTYOPT_CAPTURES") {
            let mut all = Vec::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) == Some("raw") {
                    all.extend(std::fs::read(&path).unwrap());
                }
            }
            let times = 8 * 1024 * 1024 / all.len().max(1);
            loads.push(("recorded programs".into(), all.repeat(times)));
        }
        println!("{:18} {:>12} {:>12} {:>12}", "MB/s", "model only", "centered", "no margin");
        for (name, bytes) in &loads {
            let rate = |elapsed: std::time::Duration| bytes.len() as f64 / 1e6 / elapsed.as_secs_f64();
            let start = Instant::now();
            let mut outer = Screen::new(rows, real);
            for piece in bytes.chunks(16 * 1024) {
                outer.feed(piece);
            }
            let model = rate(start.elapsed());
            let mut rates = Vec::new();
            for left in [left, 0] {
                let start = Instant::now();
                let mut center = Center::new(rows, width, left);
                let mut outer = Screen::new(rows, if left == 0 { width } else { real });
                let mut out = Vec::new();
                for piece in bytes.chunks(16 * 1024) {
                    out.clear();
                    center.feed(piece, &mut outer, &mut out);
                }
                rates.push(rate(start.elapsed()));
            }
            println!("{name:18} {model:12.1} {:12.1} {:12.1}", rates[0], rates[1]);
        }
    }

    /// Replay recorded output of real programs (`PTYOPT_CAPTURES=dir`, files `*.raw` recorded
    /// with the width capped at 80) and check that a 200 column terminal sent our output shows
    /// what an 80 column one shows for the program's own.
    #[test]
    fn replayed_captures_look_the_same_centered() {
        let Ok(dir) = std::env::var("PTYOPT_CAPTURES") else { return };
        let (rows, width, real) = (50usize, 80usize, 200usize);
        let left = (real - width) / 2;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("raw") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let bytes = std::fs::read(&path).unwrap();
            for chunk in [4096, 1024, 97] {
                let mut center = Center::new(rows, width, left);
                let mut outer = Screen::new(rows, real);
                outer.set_cursor(0, 0);
                let mut narrow = vt100::Parser::new(rows as u16, width as u16, 0);
                let mut wide = vt100::Parser::new(rows as u16, real as u16, 0);
                let mut out = Vec::new();
                center.pin(&mut outer, &mut out);
                let (mut sent, mut compared) = (out.len(), 0);
                wide.process(&out);
                for (n, piece) in bytes.chunks(chunk).enumerate() {
                    out.clear();
                    center.feed(piece, &mut outer, &mut out);
                    sent += out.len();
                    narrow.process(piece);
                    wide.process(&out);
                    if !center.inner.at_rest() {
                        continue; // the terminal has not been sent the sequence being read
                    }
                    let at = format!("{name} chunk {chunk} piece {n}");
                    for row in 0..rows as u16 {
                        let theirs = narrow.screen().rows(0, width as u16).nth(row as usize).unwrap();
                        let ours = wide.screen().rows(0, real as u16).nth(row as usize).unwrap();
                        let expect = format!("{}{}", " ".repeat(left), theirs);
                        assert_eq!(ours.trim_end(), expect.trim_end(), "row {row}: {at}");
                    }
                    let (row, col) = narrow.screen().cursor_position();
                    let ours = wide.screen().cursor_position();
                    // The vt100 crate homes the cursor on entering the alternate screen, where
                    // terminals leave it in place; programs position it themselves right after.
                    let homed_by_vt100 = narrow.screen().alternate_screen() && (row, col) == (0, 0) && ours == (0, 0);
                    if !homed_by_vt100 {
                        assert_eq!(ours, (row, col + left as u16), "cursor: {at}");
                    }
                    compared += 1;
                }
                println!("{name}: chunk {chunk}: {} bytes in, {sent} out, compared {compared}x", bytes.len());
            }
        }
    }
}
