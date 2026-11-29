//! Make URLs that the program broke across several lines clickable.
//!
//! A program told the terminal is N columns wide draws a longer URL as several
//! rows of text, and the terminal sees unrelated fragments. Once output has
//! settled we look for such URLs on the screen model and redraw their cells in
//! place, unchanged except for an OSC 8 hyperlink carrying the whole URL.
//!
//! A wrong join produces a link to the wrong address, which is worse than no
//! link, so joining is deliberately strict and anything doubtful is left alone.

use crate::screen::{Cell, Row, Screen, APP_LINK};
use std::collections::HashMap;

/// Link ids below this are reserved (`0` none, `APP_LINK`).
const FIRST_ID: u32 = 2;

/// How far short of the full width a container's right edge may be and still
/// count as "the line was cut at the edge" when the evidence is only textual.
const NEAR_EDGE: usize = 12;

/// A row made of nothing but URL proves where the edge is, if it is at least this long.
const PROOF_LEN: usize = 20;

#[derive(Default)]
pub struct Linker {
    urls: Vec<String>,
    ids: HashMap<String, u32>,
}

#[derive(Debug, PartialEq)]
struct Wrapped {
    url: String,
    /// (row, first column, end column) of each piece.
    spans: Vec<(usize, usize, usize)>,
}

impl Linker {
    fn id(&mut self, url: &str) -> u32 {
        if let Some(id) = self.ids.get(url) {
            return *id;
        }
        self.urls.push(url.to_string());
        let id = self.urls.len() as u32 - 1 + FIRST_ID;
        self.ids.insert(url.to_string(), id);
        id
    }

    /// Bytes that bring the terminal's hyperlinks in line with the wrapped URLs
    /// now on screen, leaving cursor, colors and text exactly as they were.
    /// `width` is the width the program believes the terminal has.
    pub fn patch(&mut self, screen: &mut Screen, width: usize) -> Vec<u8> {
        if !screen.can_patch() {
            return Vec::new();
        }
        let (rows, cols) = screen.size();
        let mut want = vec![0u32; rows * cols];
        for found in find_wrapped(screen, width) {
            let id = self.id(&found.url);
            for (row, start, end) in found.spans {
                want[row * cols + start..row * cols + end].fill(id);
            }
        }

        // Stretches of cells whose link differs from the one they should have.
        let mut runs: Vec<(usize, usize, usize, u32)> = Vec::new();
        for row in 0..rows {
            let line = screen.line(row);
            if line.tainted {
                continue;
            }
            let wanted = &want[row * cols..(row + 1) * cols];
            let differs = |col: usize| line.cells[col].link != APP_LINK && line.cells[col].link != wanted[col];
            let mut col = 0;
            while col < cols {
                if !differs(col) {
                    col += 1;
                    continue;
                }
                let mut start = col;
                while col < cols && differs(col) && wanted[col] == wanted[start] {
                    col += 1;
                }
                // Never start or stop in the middle of a wide character.
                if line.cells[start].width == 0 && start > 0 {
                    start -= 1;
                }
                let mut end = col;
                if end < cols && line.cells[end].width == 0 {
                    end += 1;
                }
                runs.push((row, start, end, wanted[col - 1]));
            }
        }
        if runs.is_empty() {
            return Vec::new();
        }

        let (home_row, home_col) = screen.cursor();
        let mut out = b"\x1b[?2026h".to_vec();
        let mut at = home_row;
        for &(row, start, end, id) in &runs {
            move_rows(&mut out, at, row);
            at = row;
            out.extend_from_slice(format!("\x1b[{}G", start + 1).as_bytes());
            if id >= FIRST_ID {
                let uri = encode(&self.urls[(id - FIRST_ID) as usize]);
                out.extend_from_slice(format!("\x1b]8;id=ptyopt{id};{uri}\x1b\\").as_bytes());
            }
            let mut pen = None;
            for col in start..end {
                let cell = screen.line(row).cells[col];
                if cell.width == 0 {
                    continue;
                }
                if pen != Some(cell.pen) {
                    screen.pen_at(cell.pen).write_sgr(&mut out);
                    pen = Some(cell.pen);
                }
                out.extend_from_slice(cell.ch.encode_utf8(&mut [0; 4]).as_bytes());
            }
            if id >= FIRST_ID {
                out.extend_from_slice(b"\x1b]8;;\x1b\\");
            }
            for cell in &mut screen.line_mut(row).cells[start..end] {
                cell.link = id;
            }
        }
        move_rows(&mut out, at, home_row);
        out.extend_from_slice(format!("\x1b[{}G", home_col + 1).as_bytes());
        screen.pen().write_sgr(&mut out);
        out.extend_from_slice(b"\x1b[?2026l");
        out
    }
}

/// Relative moves only: they stay correct even when the model knows rows just
/// relative to the cursor.
fn move_rows(out: &mut Vec<u8>, from: usize, to: usize) {
    if to < from {
        out.extend_from_slice(format!("\x1b[{}A", from - to).as_bytes());
    } else if to > from {
        out.extend_from_slice(format!("\x1b[{}B", to - from).as_bytes());
    }
}

/// OSC 8 wants the URI in printable ASCII.
fn encode(url: &str) -> String {
    let mut out = String::new();
    for b in url.bytes() {
        if (0x21..=0x7e).contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

fn is_url_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(c) || (!c.is_ascii() && c.is_alphanumeric())
}

fn is_blank(cell: &Cell) -> bool {
    cell.ch == ' ' && cell.width == 1
}

/// Frame characters a program may draw around text: box drawing, block elements, a plain bar.
fn is_border(c: char) -> bool {
    c == '|' || ('\u{2500}'..='\u{259f}').contains(&c)
}

/// Where the row's text starts and ends, ignoring padding and one frame character on each side.
fn bounds(row: &Row) -> Option<(usize, usize)> {
    let cells = &row.cells;
    let skip_blank = |mut i: usize| {
        while i < cells.len() && is_blank(&cells[i]) {
            i += 1;
        }
        i
    };
    let mut start = skip_blank(0);
    if start < cells.len() && is_border(cells[start].ch) {
        start = skip_blank(start + 1);
    }
    let trim_blank = |mut i: usize| {
        while i > start && is_blank(&cells[i - 1]) {
            i -= 1;
        }
        i
    };
    let mut end = trim_blank(cells.len());
    if end > start + 1 && is_border(cells[end - 1].ch) {
        end = trim_blank(end - 1);
    }
    (start < end).then_some((start, end))
}

fn starts_scheme(row: &Row, at: usize) -> bool {
    ["https://", "http://"].iter().any(|scheme| {
        scheme.chars().enumerate().all(|(i, c)| row.cells.get(at + i).is_some_and(|cell| cell.ch == c && cell.width == 1))
    })
}

/// End of the unbroken run of URL characters starting at `from`.
fn run_end(row: &Row, from: usize, limit: usize) -> usize {
    let mut end = from;
    while end < limit && (is_url_char(row.cells[end].ch) || row.cells[end].width == 0) {
        end += 1;
    }
    end
}

fn chars(row: &Row, from: usize, to: usize) -> impl Iterator<Item = char> + '_ {
    row.cells[from..to].iter().filter(|cell| cell.width != 0).map(|cell| cell.ch)
}

fn has_app_link(row: &Row, from: usize, to: usize) -> bool {
    row.cells[from..to].iter().any(|cell| cell.link == APP_LINK)
}

const TRAILING: &str = ".,;:!?'";

fn find_wrapped(screen: &Screen, width: usize) -> Vec<Wrapped> {
    let (rows, _) = screen.size();
    let mut found = Vec::new();
    for row in 0..rows {
        let line = screen.line(row);
        if line.tainted {
            continue;
        }
        let Some((first, end)) = bounds(line) else { continue };
        let mut at = first;
        while at < end {
            let word_start = at == 0 || !line.cells[at - 1].ch.is_alphanumeric();
            if !(word_start && starts_scheme(line, at)) {
                at += 1;
                continue;
            }
            let stop = run_end(line, at, end);
            // Only a URL that runs to the end of its row can continue on the next.
            if stop == end && !has_app_link(line, at, stop) {
                found.extend(follow(screen, width, row, first, at, stop));
            }
            at = stop;
        }
    }
    found
}

/// Collect the rows below that continue the URL piece at `row[start..edge]`.
fn follow(screen: &Screen, width: usize, row: usize, first: usize, start: usize, edge: usize) -> Option<Wrapped> {
    let (rows, _) = screen.size();
    let mut spans = vec![(row, start, edge)];
    let mut indent = None;
    let mut proven = false;
    let mut last = row;

    while last + 1 < rows {
        let line = screen.line(last + 1);
        if line.tainted {
            break;
        }
        let Some((left, end)) = bounds(line) else { break };
        // A continuation starts at the block's left edge and stays inside its right edge.
        if left > start || end > edge || indent.is_some_and(|i| i != left) || starts_scheme(line, left) {
            break;
        }
        let stop = run_end(line, left, end);
        if stop == left || has_app_link(line, left, stop) {
            break;
        }
        // The row is URL from edge to edge, so the URL was cut here too.
        let full = stop == end && stop == edge;
        let accepted = proven
            || edge == width
            || (full && edge - left >= PROOF_LEN)
            || (edge + NEAR_EDGE >= width && edge <= width && looks_like_tail(line, left, stop, end, start == first));
        if !accepted {
            break;
        }
        spans.push((last + 1, left, stop));
        indent = Some(left);
        last += 1;
        if !full {
            break;
        }
        proven = true;
    }
    if spans.len() < 2 {
        return None;
    }

    // Text next to the URL that sticks out past its edge means the edge was not the wrap point.
    let left = indent.unwrap_or(start);
    let sticks_out = |r: usize| {
        let line = screen.line(r);
        bounds(line).is_some_and(|(l, e)| l >= left && e > edge && chars(line, l, e).any(char::is_alphanumeric))
    };
    if (row > 0 && sticks_out(row - 1)) || (last + 1 < rows && sticks_out(last + 1)) {
        return None;
    }

    let mut url: String = spans.iter().flat_map(|&(r, s, e)| chars(screen.line(r), s, e)).collect();
    loop {
        let unbalanced = |open: char, close: char| url.matches(close).count() > url.matches(open).count();
        let strip = match url.chars().last() {
            Some(c) if TRAILING.contains(c) => true,
            Some(')') => unbalanced('(', ')'),
            Some(']') => unbalanced('[', ']'),
            _ => false,
        };
        if !strip {
            break;
        }
        url.pop();
        let piece = spans.last_mut()?;
        piece.2 -= 1;
        if piece.2 == piece.1 {
            spans.pop();
        }
    }
    (spans.len() >= 2).then_some(Wrapped { url, spans })
}

/// Without proof of where the edge is, a next row is only taken as the URL's
/// tail when it could hardly be ordinary text that follows a complete URL.
fn looks_like_tail(line: &Row, left: usize, stop: usize, end: usize, url_fills_first_row: bool) -> bool {
    let token: String = chars(line, left, stop).collect();
    let token = token.trim_end_matches(|c| TRAILING.contains(c));
    if token.chars().any(|c| "/=&%?#_".contains(c) || c.is_ascii_digit()) {
        return true;
    }
    // A lone word under a URL that fills its own row: a bare URL with a short remainder.
    stop == end && (url_fills_first_row || token.chars().any(|c| !c.is_alphabetic()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::tests::text;

    const ROWS: usize = 12;
    const COLS: usize = 120;
    const WIDTH: usize = 40;

    fn screen(bytes: &str) -> Screen {
        let mut screen = Screen::new(ROWS, COLS);
        screen.set_cursor(0, 0);
        screen.feed(bytes.as_bytes());
        screen
    }

    fn urls(bytes: &str) -> Vec<String> {
        find_wrapped(&screen(bytes), WIDTH).into_iter().map(|w| w.url).collect()
    }

    /// Break `text` into rows of `width` the way a program hard-wraps a long word.
    fn wrap(text: &str, width: usize, indent: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        chars.chunks(width).map(|c| format!("{indent}{}", c.iter().collect::<String>())).collect::<Vec<_>>().join("\r\n")
    }

    const LONG: &str = "https://example.com/a/very/long/path/that/keeps/going/and/going/until/it/wraps?q=1&r=two#frag";

    #[test]
    fn joins_a_url_cut_at_the_full_width() {
        assert_eq!(urls(&wrap(LONG, WIDTH, "")), [LONG]);
    }

    #[test]
    fn joins_inside_a_padded_or_framed_block() {
        assert_eq!(urls(&wrap(LONG, WIDTH - 4, "  ")), [LONG]);
        let framed: Vec<String> = wrap(LONG, 30, "").split("\r\n").map(|l| format!("\u{2502} {l:<30} \u{2502}")).collect();
        assert_eq!(urls(&framed.join("\r\n")), [LONG]);
    }

    #[test]
    fn joins_a_url_that_starts_mid_line_with_text_after_its_tail() {
        let text = format!("See {}", &LONG[..36]) + "\r\n" + &LONG[36..76] + "\r\n" + &LONG[76..] + " for details.";
        assert_eq!(urls(&text), [LONG]);
    }

    #[test]
    fn two_row_url_needs_a_convincing_tail() {
        let head = "https://example.com/docs/getting-s"; // 34 columns: near the edge, not at it
        assert_eq!(urls(&format!("  {head}\r\n  tarted/index.html and more")), [format!("{head}tarted/index.html")]);
        assert_eq!(urls(&format!("  {head}\r\n  tarted")), [format!("{head}tarted")]);
        // Ordinary words after a URL that simply ended its line.
        assert!(urls(&format!("  {head}\r\n  is where it lives")).is_empty());
        assert!(urls(&format!("go {head}\r\n  here.")).is_empty());
    }

    #[test]
    fn leaves_unrelated_rows_alone() {
        // Short URL nowhere near the edge.
        assert!(urls("https://example.com/x\r\nnext line").is_empty());
        // Two URLs listed one per line.
        assert!(urls(&format!("{}\r\n{}", &LONG[..WIDTH], "https://example.org/other")).is_empty());
        // Next row is indented further than the URL starts.
        assert!(urls(&format!("{}\r\n      {}", &LONG[..WIDTH], &LONG[WIDTH..60])).is_empty());
        // A blank row in between.
        assert!(urls(&format!("{}\r\n\r\n{}", &LONG[..WIDTH], &LONG[WIDTH..60])).is_empty());
        // The neighbouring text is wider than the URL row, so the URL did not hit an edge.
        let head = "https://example.com/docs/getting-s";
        assert!(urls(&format!("some text that is clearly longer than it\r\n{head}\r\ntarted/x")).is_empty());
        // A URL that fits on its row.
        assert!(urls(&format!("{} and more\r\ntext", &LONG[..20])).is_empty());
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_the_url() {
        assert_eq!(urls(&wrap(&format!("({LONG})."), WIDTH, "")), [LONG]);
        let wiki = "https://example.com/wiki/Some_Very_Long_Article_Name_(disambiguation)";
        assert_eq!(urls(&(wrap(wiki, WIDTH, "") + ", see")), [wiki]);
    }

    #[test]
    fn skips_links_the_program_made_and_width_risky_rows() {
        let linked = format!("\x1b]8;;{LONG}\x1b\\{}\x1b]8;;\x1b\\", wrap(LONG, WIDTH, ""));
        assert!(urls(&linked).is_empty());
        let tainted = format!("{}\r\n\u{2714}\u{fe0f}", wrap(LONG, WIDTH, ""));
        assert_eq!(urls(&tainted), [LONG]);
        let tainted_row = wrap(LONG, WIDTH, "").replacen("\r\n", "\r\n\u{200d}\r", 1);
        assert!(urls(&tainted_row).is_empty());
    }

    #[test]
    fn patch_links_every_piece_and_restores_the_cursor() {
        let mut screen = screen(&format!("\x1b[3;1H\x1b[1;34m{}\x1b[0;32m\r\n\r\n$ ", wrap(LONG, WIDTH, "")));
        let mut linker = Linker::default();
        let patch = String::from_utf8(linker.patch(&mut screen, WIDTH)).unwrap();

        let open = format!("\x1b]8;id=ptyopt2;{LONG}\x1b\\");
        let expected = format!(
            "\x1b[?2026h\x1b[4A\x1b[1G{open}\x1b[0;1;34m{}\x1b]8;;\x1b\\\x1b[1B\x1b[1G{open}\x1b[0;1;34m{}\x1b]8;;\x1b\\\
             \x1b[1B\x1b[1G{open}\x1b[0;1;34m{}\x1b]8;;\x1b\\\x1b[2B\x1b[3G\x1b[0;32m\x1b[?2026l",
            &LONG[..40],
            &LONG[40..80],
            &LONG[80..]
        );
        assert_eq!(patch, expected);
        // Nothing left to do once the links are in place.
        assert!(linker.patch(&mut screen, WIDTH).is_empty());
    }

    #[test]
    fn patch_follows_a_url_as_it_grows_and_unlinks_when_it_goes() {
        let mut screen = screen(&wrap(&LONG[..60], WIDTH, ""));
        let mut linker = Linker::default();
        let first = String::from_utf8(linker.patch(&mut screen, WIDTH)).unwrap();
        assert!(first.contains(&format!(";{}\x1b\\", &LONG[..60])));

        screen.feed(format!("{}\r\n{}", &LONG[60..80], &LONG[80..]).as_bytes());
        let second = String::from_utf8(linker.patch(&mut screen, WIDTH)).unwrap();
        assert!(second.contains(&format!(";{LONG}\x1b\\")));
        assert_eq!(second.matches("\x1b]8;id=").count(), 3, "every piece gets the longer URL");

        // The program rewrites the second and third rows with something else: row one loses its link.
        screen.feed(b"\x1b[2;1H\x1b[J\r\nplain words here");
        let third = String::from_utf8(linker.patch(&mut screen, WIDTH)).unwrap();
        assert!(!third.contains("\x1b]8;id="));
        assert!(third.contains(&LONG[..40]));
        assert!(linker.patch(&mut screen, WIDTH).is_empty());
    }

    #[test]
    fn patch_changes_nothing_a_terminal_would_show() {
        // Replay through an independent emulator with and without the patches.
        let frames = [
            format!("\x1b[2J\x1b[H\x1b[1mTitle\x1b[0m\r\n\x1b[36m{}\x1b[0m\r\n", wrap(LONG, WIDTH, "")),
            "\x1b[3A\x1b[2K> typing".to_string(),
            format!("\x1b[8;3H\x1b[4;38;5;33m{}\x1b[0m tail", wrap(&LONG[..70], WIDTH - 6, "  ").trim_start()),
            "\r\n\x1b[7mstatus\x1b[0m \u{d55c}\u{ae00} done".to_string(),
        ];
        let mut model = Screen::new(ROWS, COLS);
        model.set_cursor(0, 0);
        let mut linker = Linker::default();
        let mut plain = vt100::Parser::new(ROWS as u16, COLS as u16, 0);
        let mut patched = vt100::Parser::new(ROWS as u16, COLS as u16, 0);
        let mut patches = 0;
        for frame in &frames {
            plain.process(frame.as_bytes());
            patched.process(frame.as_bytes());
            model.feed(frame.as_bytes());
            let patch = linker.patch(&mut model, WIDTH);
            patches += !patch.is_empty() as usize;
            patched.process(&patch);
            assert_eq!(plain.screen().contents_formatted(), patched.screen().contents_formatted());
            assert_eq!(plain.screen().cursor_position(), patched.screen().cursor_position());
        }
        assert!(patches >= 2);
        assert_eq!(text(&model, 0), "Title");
    }

    /// Replay recorded output of real programs (`PTYOPT_CAPTURES=dir`, files `*.raw`
    /// recorded in a 200x50 terminal capped at 80) and check, after every read-sized
    /// piece, that an independent emulator shows the same screen with and without our
    /// patches. Patching after every piece is far more often than happens live. Some
    /// runs start without knowing the cursor row, and some resize the terminal midway.
    #[test]
    fn replayed_captures_look_the_same_with_patches() {
        let Ok(dir) = std::env::var("PTYOPT_CAPTURES") else { return };
        let (rows, cols, width) = (50, 200, 80);
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("raw") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let bytes = std::fs::read(&path).unwrap();
            for (chunk, anchor, resize_at) in [
                (1024, true, None),
                (1024, false, None),
                (97, true, None),
                (61, false, None),
                (4096, true, None),
                (512, true, Some(3)),
                (512, true, Some(2)),
                (256, false, Some(1)),
            ] {
                let pieces: Vec<&[u8]> = bytes.chunks(chunk).collect();
                let resize_piece = resize_at.map(|parts| pieces.len() * parts / 4);
                let mut model = Screen::new(rows, cols);
                if anchor {
                    model.set_cursor(0, 0);
                }
                let mut linker = Linker::default();
                let mut plain = vt100::Parser::new(rows as u16, cols as u16, 0);
                let mut patched = vt100::Parser::new(rows as u16, cols as u16, 0);
                let (mut patches, mut compared) = (0, 0);
                for (n, piece) in pieces.iter().enumerate() {
                    let at = format!("{name} chunk {chunk} anchored {anchor} resize {resize_piece:?} piece {n}");
                    if resize_piece == Some(n) {
                        plain.set_size(rows as u16 - 6, cols as u16 - 30);
                        patched.set_size(rows as u16 - 6, cols as u16 - 30);
                        model.resize(rows - 6, cols - 30);
                    }
                    plain.process(piece);
                    patched.process(piece);
                    model.feed(piece);

                    // While rows are known exactly, our picture must agree with the emulator's.
                    // (vt100 lacks a few sequences the captures do not use; see screen tests.)
                    if anchor && resize_piece.is_none() && model.can_patch() {
                        let theirs: Vec<String> = plain.screen().rows(0, cols as u16).collect();
                        for (row, want) in theirs.iter().enumerate() {
                            if !model.line(row).tainted {
                                assert_eq!(text(&model, row), want.trim_end(), "model row {row}: {at}");
                            }
                        }
                        compared += 1;
                    }

                    let patch = linker.patch(&mut model, width);
                    patches += !patch.is_empty() as usize;
                    patched.process(&patch);
                    assert_eq!(plain.screen().contents(), patched.screen().contents(), "text differs: {at}");
                    assert_eq!(
                        plain.screen().contents_formatted(),
                        patched.screen().contents_formatted(),
                        "attributes differ: {at}"
                    );
                    assert_eq!(plain.screen().cursor_position(), patched.screen().cursor_position(), "cursor: {at}");
                }
                if std::env::var("PTYOPT_DUMP").is_ok() && chunk == 4096 {
                    for (row, line) in plain.screen().rows(0, cols as u16).enumerate() {
                        if !line.trim().is_empty() {
                            println!("{row:3} |{}", line.trim_end());
                        }
                    }
                }
                println!(
                    "{name}: chunk {chunk} anchored {anchor} resize {resize_piece:?}: {patches} patches, \
                     {} urls, model checked {compared}x",
                    linker.urls.len()
                );
            }
        }
    }

    #[test]
    fn non_ascii_urls_are_percent_encoded_in_the_link() {
        let url = "https://ko.example.org/wiki/\u{d55c}\u{ad6d}\u{c5b4}_\u{bb38}\u{c11c}/abcdefghij";
        let mut screen = screen(&format!("{}\r\n{}", &url[..url.char_indices().nth(35).unwrap().0], "abcdefghij/x"));
        // Row one: 28 ASCII + 3 wide + '_' + 2 wide + '/' = 40 columns exactly.
        let mut linker = Linker::default();
        let patch = String::from_utf8(linker.patch(&mut screen, WIDTH)).unwrap();
        assert!(patch.contains(";https://ko.example.org/wiki/%ED%95%9C%EA%B5%AD%EC%96%B4_%EB%AC%B8%EC%84%9C/abcdefghij/x\x1b\\"), "{patch:?}");
    }
}
