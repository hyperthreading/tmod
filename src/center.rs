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

use crate::screen::{leading_char, plainly_wide, Screen};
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

/// Whether `piece` erases, inserts or deletes at the cursor: what calls off a pending wrap
/// without moving the cursor anywhere else.
fn calls_off_a_wrap(piece: &[u8]) -> bool {
    let [0x1b, b'[', params @ .., last] = piece else { return false };
    matches!(last, b'K' | b'J' | b'X' | b'P' | b'@') && params.iter().all(|b| b.is_ascii_digit() || matches!(b, b';' | b'?'))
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

/// The parameters and final byte of the `CSI` sequence `bytes` starts with, if it is all
/// there and has nothing but parameters in it.
fn plain_sequence(bytes: &[u8]) -> Option<(&[u8], u8)> {
    let rest = bytes.strip_prefix(b"\x1b[")?;
    let len = rest.iter().position(|b| !(0x30..=0x3f).contains(b)).unwrap_or(rest.len());
    match rest.get(len) {
        Some(&last @ 0x40..=0x7e) => Some((&rest[..len], last)),
        _ => None,
    }
}

/// The length of the `OSC` string `bytes` starts with, if it is all there and ends the
/// usual way; otherwise 0.
fn whole_string(bytes: &[u8]) -> usize {
    let Some(end) = bytes.iter().skip(2).position(|b| matches!(b, 0x07 | 0x18 | 0x1a | 0x1b)) else { return 0 };
    match bytes[end + 2..] {
        [0x07, ..] => end + 3,
        [0x1b, b'\\', ..] => end + 4,
        _ => 0,
    }
}

/// Whether these are the parameters of a private mode that can be set or reset without
/// the cursor going anywhere and without text being written any differently afterwards.
fn keeps_the_cursor(params: &[u8]) -> bool {
    let Some(mode) = params.strip_prefix(b"?") else { return false };
    // Not origin mode, autowrap, 132 columns, margins, or the alternate screen and the
    // cursor saved with it.
    !mode.is_empty()
        && mode.len() <= 4
        && mode.iter().all(u8::is_ascii_digit)
        && !matches!(mode, b"3" | b"6" | b"7" | b"47" | b"69" | b"1047" | b"1048" | b"1049")
}

/// By hand, because one is written for every line and every cursor address.
fn push_number(mut n: usize, into: &mut Vec<u8>) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    into.extend_from_slice(&digits[at..]);
}

/// `CSI n G`, which moves the cursor to a column (0-based here) of its row.
fn push_column_address(col: usize, into: &mut Vec<u8>) {
    into.extend_from_slice(b"\x1b[");
    push_number(col + 1, into);
    into.push(b'G');
}

fn send_column(col: usize, outer: &mut Screen, out: &mut Vec<u8>) {
    let start = out.len();
    push_column_address(col, out);
    outer.feed(&out[start..]);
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
            // Most of what a program writes is text, colors and line ends, and where those
            // leave the two cursors can be told without asking: such a stretch comes out
            // the same sent whole as sent a piece at a time.
            if !self.moved && self.inner.at_rest() && self.in_step(outer) {
                let len = self.stretch(&bytes[at..], outer, out);
                if len > 0 {
                    at += len;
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

    /// Send on as much of the start of `bytes` as needs no looking at: characters that fit
    /// on the cursor's row without reaching the program's right edge and, while the
    /// program's terminal is in its ordinary modes, the commonest controls, whose effect
    /// on the two cursors is known beforehand (colors, line ends, cursor addresses, which
    /// are moved over here, and a few that leave the column alone). Returns how many
    /// bytes that was. Anything else ends the stretch: other controls, a character of
    /// uncertain width, one cut off by the end of `bytes`.
    fn stretch(&mut self, bytes: &[u8], outer: &mut Screen, out: &mut Vec<u8>) -> usize {
        let centered = self.left > 0;
        // With no margin nothing is rewritten, and everything is `inner`'s business.
        let ordinary = !centered || self.inner.writes_plainly();
        let mut room = if centered { self.width.saturating_sub(self.inner.column()) } else { usize::MAX };
        // Whether erasing would leave the default background behind: known at the start,
        // and after that only as far as the colors chosen on the way are simple to follow.
        let mut plain_ground = !self.inner.erases_in_color();
        let start = out.len();
        let (mut at, mut copied) = (0, 0);
        while at < bytes.len() {
            match bytes[at] {
                0x20..=0x7e if room > 0 => {
                    at += 1;
                    room -= 1;
                }
                b'\r' if ordinary => {
                    at += 1;
                    if centered {
                        // The start of the row is the margin's width further in.
                        out.extend_from_slice(&bytes[copied..at]);
                        push_column_address(self.left, out);
                        copied = at;
                        room = self.width;
                    }
                }
                // Not from the last column with a wrap pending, which a line feed calls off.
                b'\n' if ordinary && room > 0 => at += 1,
                // A title, a hyperlink, the clipboard: nothing the cursor moves for.
                0x1b if ordinary && bytes.get(at + 1) == Some(&b']') => match whole_string(&bytes[at..]) {
                    0 => break,
                    len => at += len,
                },
                0x1b if ordinary => {
                    let Some((params, last)) = plain_sequence(&bytes[at..]) else { break };
                    let len = params.len() + 3;
                    let digits = |allowed: &[u8]| params.iter().all(|b| b.is_ascii_digit() || allowed.contains(b));
                    match last {
                        b'm' if digits(b";:") => {
                            if matches!(params, b"" | b"0") {
                                plain_ground = true;
                            } else if params.contains(&b'4') || params.windows(2).any(|pair| pair == b"10") {
                                // It may have set a background (40-49, 100-107).
                                plain_ground = false;
                            }
                        }
                        // In a color it has to be kept out of the margins, which takes a look.
                        // So does erasing with a wrap pending, which calls the wrap off.
                        b'K' if digits(b"") && plain_ground && room > 0 => {}
                        // Forward, short of the last column, where the two terminals differ.
                        b'C' if digits(b"") && room > self.column_named(params, false) => {
                            room -= self.column_named(params, false);
                        }
                        // Up, down, and erasing in the display: the column stays, but for a
                        // pending wrap, which they call off like a line feed.
                        b'A' | b'B' | b'J' if digits(b"") && room > 0 => {}
                        b'h' | b'l' if keeps_the_cursor(params) => {}
                        b'H' | b'f' | b'G' | b'`' if digits(b";") => {
                            if centered {
                                let named = if matches!(last, b'G' | b'`') { 0 } else { 1 };
                                let mut fields = params.split(|b| *b == b';');
                                let column = self.column_named(fields.nth(named).unwrap_or(b""), false);
                                out.extend_from_slice(&bytes[copied..at]);
                                copied = at;
                                if !self.rewrite(&bytes[at..at + len], out) {
                                    break;
                                }
                                copied = at + len;
                                room = self.width + 1 - column;
                            }
                        }
                        _ => break,
                    }
                    at += len;
                }
                0xe3..=0xed if room >= 2 && plainly_wide(&bytes[at..]).is_some() => {
                    at += 3;
                    room -= 2;
                }
                0xc2..=0xf4 => {
                    let Some((c, len)) = leading_char(&bytes[at..]) else { break };
                    match c.width() {
                        Some(width @ 1..=2) if width <= room => {
                            at += len;
                            room -= width;
                        }
                        _ => break,
                    }
                }
                _ => break,
            }
        }
        if at == 0 {
            return 0;
        }
        out.extend_from_slice(&bytes[copied..at]);
        self.inner.feed(&bytes[..at]);
        debug_assert!(!centered || !ordinary || self.inner.column() + room == self.width, "lost count of the column");
        if !centered {
            // A wrap seen here must not be acted on once there is a margin.
            self.inner.take_autowrapped();
            outer.watch_past(usize::MAX);
            outer.feed(&out[start..]);
            return at;
        }
        outer.watch_past(self.left + self.width);
        outer.feed(&out[start..]);
        // Neither should find anything to do after an ordinary stretch.
        if let Some(row) = outer.take_spill() {
            self.wipe_margin(row, outer, out);
        }
        self.pin(outer, out);
        at
    }

    /// Send on one complete character or control sequence, which `inner` has already read.
    fn pass(&mut self, piece: &[u8], outer: &mut Screen, out: &mut Vec<u8>) {
        if let Some((c, count)) = self.inner.take_repeat() {
            let mut bytes = [0; 4];
            let one = c.encode_utf8(&mut bytes).as_bytes();
            for _ in 0..count {
                self.inner.feed(one);
                if self.left > 0 {
                    // Written out, so that each one wraps where the program's terminal wraps it.
                    self.pass(one, outer, out);
                }
            }
            if self.left > 0 {
                return;
            }
            // With no margin the terminal wraps them there itself, and is sent what was written.
        }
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
            0x1b => {
                if calls_off_a_wrap(piece) {
                    // The program's cursor is back in its last column, which is where the
                    // erasing starts; the terminal's is still a column past it.
                    self.pin(outer, out);
                }
                let start = out.len();
                match self.rewrite(piece, out) {
                    true => outer.feed(&out[start..]),
                    false => send(piece, outer, out),
                }
            }
            0x00..=0x1f | 0x7f => send(piece, outer, out),
            _ => {
                // A wide character with one column left to go in, which the real terminal
                // would draw half in the margin.
                let cramped = outer.column() + 1 == self.left + self.width
                    && leading_char(piece).is_some_and(|(c, _)| c.width() == Some(2));
                if wrapped {
                    if cramped {
                        // The program's terminal blanks that column and wraps.
                        send(b"\x1b[X", outer, out);
                    }
                    // The program's terminal would have wrapped; the real one has room to spare.
                    send(b"\n", outer, out);
                    send_column(self.left, outer, out);
                }
                // With wrapping off the program's terminal does not draw it at all.
                if wrapped || !cramped {
                    send(piece, outer, out);
                }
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
        let edge = self.left + self.width;
        if outer.line(row).cells[edge - 1].width == 2 {
            // A wide character half way out goes whole, and the half inside is erased in
            // the color that erasing has now, as the program's terminal leaves it.
            wipe.extend_from_slice(format!("\x1b[{edge}G\x1b[X").as_bytes());
        }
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

    /// The column of the program's screen (1-based) that a parameter names.
    fn column_named(&self, field: &[u8], right_edge: bool) -> usize {
        // However big the number, it is the last column: what the model of the program's
        // screen makes of it too, and the two have to agree.
        let number = field.iter().fold(0usize, |n, &b| n.saturating_mul(10).saturating_add((b - b'0') as usize));
        match number {
            0 if right_edge => self.width,
            0 => 1,
            n => n.min(self.width),
        }
    }

    /// Write the same control sequence with its columns moved `left` over, for those that
    /// name columns. False, with nothing written, for any other.
    fn rewrite(&self, piece: &[u8], into: &mut Vec<u8>) -> bool {
        let Some(body) = piece.strip_prefix(b"\x1b[") else { return false };
        let Some((&last, rest)) = body.split_last() else { return false };
        let split = rest.iter().position(|b| !(b.is_ascii_digit() || *b == b';')).unwrap_or(rest.len());
        let (params, inter) = rest.split_at(split);

        if inter.is_empty() && last == b'P' && params.iter().all(u8::is_ascii_digit) {
            // What moves up from the right has to come from the program's edge, not from
            // the margin, which may have been painted: delete, then put as many blanks in
            // there, which are in the color that erasing has now.
            let (_, col) = self.inner.cursor();
            let count = self.column_named(params, false).min(self.width - col);
            let edge = self.left + self.width;
            into.extend_from_slice(format!("\x1b[{count}P\x1b[{}G\x1b[{count}@", edge - count + 1).as_bytes());
            return true;
        }
        if inter.is_empty() && last == b'K' && self.inner.erases_in_color() {
            return match self.erase_in_line(params) {
                Some(erase) => {
                    into.extend_from_slice(&erase);
                    true
                }
                None => false,
            };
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
            _ => return false,
        };
        let given = params.split(|b| *b == b';').count();
        if given > most {
            return false;
        }
        let count = columns.iter().map(|&(index, _)| index + 1).fold(given, usize::max);
        let mut fields = params.split(|b| *b == b';');
        into.extend_from_slice(b"\x1b[");
        for index in 0..count {
            if index > 0 {
                into.push(b';');
            }
            let field = fields.next().unwrap_or(b"");
            match columns.iter().find(|&&(column, _)| column == index) {
                Some(&(_, right_edge)) => push_number(self.left + self.column_named(field, right_edge), into),
                None => into.extend_from_slice(field),
            }
        }
        into.extend_from_slice(inter);
        into.push(last);
        true
    }

    /// Erase part of the row without touching the margins. `pin` puts the cursor back after.
    fn erase_in_line(&self, params: &[u8]) -> Option<Vec<u8>> {
        let (_, col) = self.inner.cursor();
        let erase = match params {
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
    #[cfg(feature = "ghostty")]
    use crate::screen::tests::jumble;
    use crate::screen::tests::jumble_with;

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

    /// The same as `assert_same_picture`, as Ghostty's terminal sees it: every cell of the
    /// program's screen the same `left` columns over, style and all, and empty margins.
    /// `grounds`: the background of empty cells is looked at too. Not for just any output:
    /// erasing the display and scrolling in a color paint the margins, and Ghostty repaints
    /// the cell that a wide character left empty when it wrapped, whenever something is
    /// erased, inserted or deleted on that row afterwards.
    #[cfg(feature = "ghostty")]
    fn assert_same_picture_in_ghostty(narrow: &crate::ghostty::Ghostty, wide: &crate::ghostty::Ghostty, left: usize, grounds: bool, at: &str) {
        use ghostty_vt::style::StyleColor;
        let ((rows, width), (_, real)) = (narrow.size(), wide.size());
        let seen = |mut cell: crate::ghostty::Shown| {
            if !grounds {
                cell.ground = StyleColor::None;
            }
            cell
        };
        for row in 0..rows {
            for col in 0..real {
                let ours = seen(wide.cell(row, col));
                if (left..left + width).contains(&col) {
                    assert_eq!(ours, seen(narrow.cell(row, col - left)), "row {row} column {col}: {at}");
                } else {
                    // A space that was written looks no different from an empty cell.
                    let empty = ours.ch == ' ' && ours.style == Default::default() && ours.ground == StyleColor::None;
                    assert!(empty, "row {row} column {col} in the margin is {ours:?}: {at}");
                }
            }
        }
        let (row, col) = narrow.cursor();
        assert_eq!(wide.cursor(), (row, col + left), "cursor: {at}");
    }

    /// Feed `steps` to a centerer, and what the program wrote and what the terminal was
    /// sent to two of Ghostty's terminals, comparing the two after every step.
    #[cfg(feature = "ghostty")]
    fn assert_centered_in_ghostty<S: AsRef<[u8]>>(steps: &[S], (rows, width, real): (usize, usize, usize), chunk: usize, grounds: bool, name: &str) {
        use crate::ghostty::Ghostty;
        let left = (real - width) / 2;
        let fresh = || {
            let mut center = Center::new(rows, width, left);
            let mut outer = Screen::new(rows, real);
            outer.set_cursor(0, 0);
            let mut wide = Ghostty::new(rows, real);
            let mut out = Vec::new();
            center.pin(&mut outer, &mut out);
            wide.feed(&out);
            (center, outer, Ghostty::new(rows, width), wide)
        };
        let (mut center, mut outer, mut narrow, mut wide) = fresh();
        let mut out = Vec::new();
        for (n, step) in steps.iter().enumerate() {
            out.clear();
            for piece in step.as_ref().chunks(chunk) {
                center.feed(piece, &mut outer, &mut out);
            }
            narrow.feed(step.as_ref());
            wide.feed(&out);
            if center.inner.off_the_map() || outer.forgotten() > 1 {
                // Where terminals go different ways (see `off_the_map`), or the copy of the
                // terminal's screen has forgotten what is on it, and with that what there
                // is to keep out of the margins: start again.
                (center, outer, narrow, wide) = fresh();
            } else if center.inner.at_rest() {
                let step = String::from_utf8_lossy(step.as_ref());
                assert_same_picture_in_ghostty(&narrow, &wide, left, grounds, &format!("{name} step {n} ({step:?}), chunk {chunk}"));
            }
        }
    }

    fn assert_same_picture_however_split<S: AsRef<[u8]>>(steps: &[S]) {
        for chunk in [usize::MAX, 1, 3, 7] {
            assert_same_picture(steps, chunk);
        }
        assert_same_picture_in_a_terminal(steps);
    }

    /// The part of that which a real terminal's own code judges, when it is there to ask
    /// (the `ghostty` feature): on its own for what the vt100 crate gets wrong.
    fn assert_same_picture_in_a_terminal<S: AsRef<[u8]>>(steps: &[S]) {
        #[cfg(feature = "ghostty")]
        for chunk in [usize::MAX, 1, 3, 7] {
            assert_centered_in_ghostty(steps, (ROWS, WIDTH, REAL), chunk, true, "");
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
    fn anything_comes_out_the_same_however_it_is_split() {
        // Whole stretches are sent on at once when they arrive whole, and piece by piece
        // when they do not: the terminal must be sent the same either way.
        for seed in 1..=24 {
            // With some that terminals take differently, which only have to come out the same.
            let stream = jumble_with(seed, 6000, &["\x1b[1;2;3H", "\x1b[2;3;4;9$z"]);
            let whole = centered(&[&stream], usize::MAX).concat();
            for chunk in [1, 2, 5, 64, 1000] {
                assert!(centered(&[&stream], chunk).concat() == whole, "seed {seed}, in pieces of {chunk}");
            }
        }
    }

    #[test]
    #[cfg(feature = "ghostty")]
    fn anything_is_drawn_the_same_in_the_middle() {
        // In pieces of 40 bytes, so that the picture is looked at often.
        for seed in 1..=48 {
            let stream = jumble(seed, 6000);
            let steps: Vec<&[u8]> = stream.chunks(40).collect();
            for chunk in [usize::MAX, 1] {
                assert_centered_in_ghostty(&steps, (ROWS, WIDTH, REAL), chunk, false, &format!("seed {seed}"));
            }
        }
    }

    #[test]
    #[cfg(feature = "ghostty")]
    fn replayed_captures_look_the_same_centered_in_ghostty() {
        let Ok(dir) = std::env::var("PTYOPT_CAPTURES") else { return };
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("raw") {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            let steps: Vec<&[u8]> = bytes.chunks(97).collect();
            assert_centered_in_ghostty(&steps, (50, 80, 200), usize::MAX, true, &path.file_name().unwrap().to_string_lossy());
        }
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
            // With the last column erased: see below for what becomes of a character there.
            "\x1b[1;40H\x1b[K\x1b[1;38H12\u{ae00}3",
            "\x1b[2;40Hx\x1b[3;40Hz\r\nnext",
            &format!("\x1b[12;1H{long}"),
        ]);
        // A wide character with one column left wraps, and a terminal blanks that column
        // (the vt100 crate leaves what was in it).
        assert_same_picture_in_a_terminal(&[long.as_str(), "\x1b[1;38H12\u{ae00}3", "\x1b[45m\x1b[2;39Hx\u{ae00}"]);
        assert_eq!(one("\x1b[2;39Hx\u{ae00}"), "\x1b[41G\x1b[2;79Hx\x1b[X\n\x1b[41G\u{ae00}");
        // With wrapping off it is not drawn at all, and the last column keeps what it has.
        assert_same_picture_in_a_terminal(&["\x1b[?7l\x1b[2;38Hab\u{ae00}c", "\u{ae00}\x1b[3b", "\x1b[?7h\u{ae00}"]);
        // A repeat is written out, to wrap where the program's terminal wraps it.
        assert_same_picture_in_a_terminal(&["\x1b[2;38Hab\x1b[5b", "\x1b[4;37H\u{ae00}\x1b[3b", "\x1b[6;1H\x1b[2b"]);
        assert_eq!(one("\x1b[2;39Hab\x1b[2b"), "\x1b[41G\x1b[2;79Hab\n\x1b[41Gbb");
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
            "\x1b[0m\x1b[9;3Hplain\x1b[K\x1b[2K",
        ]);
        // With a wrap pending the cursor is in the last column, which is erased with the rest
        // (not by the vt100 crate), and the wrap is called off.
        let full = "0123456789".repeat(4);
        assert_same_picture_in_a_terminal(&[
            format!("\x1b[44m\x1b[8;1H{full}\x1b[K"),
            "x".to_string(),
            format!("\x1b[0m\x1b[10;1H{full}\x1b[K"),
            "y".to_string(),
            format!("\x1b[11;1H{full}\x1b[2X\x1b[5;1H{full}\x1b[J"),
            format!("\x1b[3;1H{full}\x1b[P\x1b[4;1H{full}\x1b[@z"),
        ]);
        assert_eq!(one(format!("\x1b[44m\x1b[8;1H{full}\x1b[K")), format!("\x1b[41G\x1b[44m\x1b[8;41H{full}\x1b[80G\x1b[1X"));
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
    /// With `PTYOPT_CAPTURES=dir`, recorded output of real programs is measured too, and
    /// with `--features ghostty`, how fast Ghostty's terminal reads the same.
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
        println!("{:18} {:>12} {:>12} {:>12} {:>12} {:>12}", "MB/s", "model only", "cursor only", "ghostty", "centered", "no margin");
        for (name, bytes) in &loads {
            // The best of a few runs: the machine has other things to do.
            let best = |run: &dyn Fn()| {
                let fastest = (0..5).map(|_| (Instant::now(), run()).0.elapsed()).min().unwrap();
                bytes.len() as f64 / 1e6 / fastest.as_secs_f64()
            };
            let model = best(&|| {
                let mut outer = Screen::new(rows, real);
                for piece in bytes.chunks(16 * 1024) {
                    outer.feed(piece);
                }
            });
            // The model that follows the cursor and the modes without keeping the content.
            let cursor = best(&|| {
                let mut inner = Screen::without_content(rows, real);
                for piece in bytes.chunks(16 * 1024) {
                    inner.feed(piece);
                }
            });
            #[cfg(feature = "ghostty")]
            let ghostty = format!("{:.1}", best(&|| {
                let mut terminal = crate::ghostty::Ghostty::new(rows, real);
                for piece in bytes.chunks(16 * 1024) {
                    terminal.feed(piece);
                }
            }));
            #[cfg(not(feature = "ghostty"))]
            let ghostty = "-";
            let rates: Vec<f64> = [left, 0]
                .iter()
                .map(|&left| {
                    best(&|| {
                        let mut center = Center::new(rows, width, left);
                        let mut outer = Screen::new(rows, if left == 0 { width } else { real });
                        let mut out = Vec::new();
                        for piece in bytes.chunks(16 * 1024) {
                            out.clear();
                            center.feed(piece, &mut outer, &mut out);
                        }
                    })
                })
                .collect();
            println!("{name:18} {model:12.1} {cursor:12.1} {ghostty:>12} {:12.1} {:12.1}", rates[0], rates[1]);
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
