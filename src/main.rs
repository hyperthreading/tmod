//! tmod: run a terminal program with its width capped at N columns.
//!
//! The child runs on its own pty whose reported width is min(N, real width).
//! Bytes are relayed untouched in both directions, so the outer terminal still
//! does its own selection, link detection and OSC 8 handling. The only thing
//! rewritten is the terminal's own answer to "how wide are you?" on the input
//! side, which would otherwise leak the real width to the child.
//!
//! One thing is added to the output: when it has settled, URLs the program
//! broke across rows are redrawn in place with a hyperlink (see `links`).
//!
//! With `--center` the output is no longer untouched: cursor positions are
//! moved over so the program's screen sits in the middle (see `center`), and
//! the mouse and cursor positions the terminal reports are moved back.
//!
//! And one kind of report is rewritten: what the program tells the terminal about
//! starting it again is told again about this process (see `resume`).
//!
//! The width can be changed while the program runs: SIGUSR1 makes it one step wider,
//! SIGUSR2 one step narrower, and SIGURG lifts the cap or puts it back.

mod center;
#[cfg(all(test, feature = "ghostty"))]
mod ghostty;
mod links;
mod resume;
mod screen;

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStringExt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const DEFAULT_COLS: u16 = 100;
/// The width that `--reader` asks for.
const READER_COLS: u16 = 100;
/// How far one SIGUSR1 or SIGUSR2 moves the width, and the grid it moves along.
const WIDTH_STEP: u16 = 10;
/// The signals do not make the program narrower than this.
const NARROWEST: u16 = 20;
/// Stop reading the keyboard while this much input is still waiting for the child.
const INPUT_QUEUE_LIMIT: usize = 1 << 20;
/// Output must be quiet this long before wrapped URLs are re-linked.
const PATCH_IDLE: Duration = Duration::from_millis(30);
/// After the child exits, how long to keep collecting output it left behind.
const EXIT_DRAIN: Duration = Duration::from_millis(100);
/// After the child stops, how long to keep collecting what it wrote just before. That
/// output can become readable a moment after the news of the stop (on Linux a pty hands
/// it over a little after the write), and once we stop too it would wait for the resume.
const STOP_DRAIN: Duration = Duration::from_millis(20);
/// How long the terminal gets to answer the cursor position request at startup.
const CURSOR_REPLY_WAIT: Duration = Duration::from_millis(200);
/// How long the program is told a slightly different size, to make it redraw
/// after its screen has moved but not changed size.
const REDRAW_NUDGE: Duration = Duration::from_millis(60);
/// A pty hands its reader no more than this at a time (on macOS; elsewhere it is
/// some multiple of it), and wakes the reader for each piece.
const PTY_BLOCK: usize = 1024;
/// How long the end of a burst of output may wait for the rest of the burst.
const OUTPUT_HOLD: Duration = Duration::from_millis(1);

const USAGE: &str = "\
Usage: tmod [-r] [-c COLS] [--center] [--] COMMAND [ARGS...]

Run COMMAND with the terminal width capped at COLS columns. Output is passed
through unchanged, so links and text selection behave as they do without it.
A URL that COMMAND breaks across rows is made clickable as one link.

Options:
  -r, --reader      For reading: 100 columns, in the middle of the terminal.
                    The same as --cols 100 --center; a --cols given as well
                    sets the width.
  -c, --cols COLS   Maximum width in columns (default: $TMOD_COLS, else 100)
      --center      Draw COMMAND in the middle of the terminal instead of at the
                    left edge (also: TMOD_CENTER=1). Cursor positions in the
                    output are rewritten to do this.
      --no-links    Do not re-link URLs broken across rows
  -h, --help        Show this help
  -V, --version     Show the version

While COMMAND runs, SIGUSR1 makes it 10 columns wider and SIGUSR2 10 columns
narrower (kill -USR1 PID), between 20 columns and the terminal's width.
SIGURG gives it the terminal's whole width, and the next one caps it again.

When stdin or stdout is not a terminal, COMMAND is run directly.
";

fn main() {
    let Options { cols, links, center, ahead, command } = parse_args();

    // An inherited COLUMNS/LINES would override what the child reads from its pty.
    std::env::remove_var("COLUMNS");
    std::env::remove_var("LINES");

    let argv: Vec<CString> = command
        .into_iter()
        .map(|a| CString::new(a.into_vec()).unwrap_or_else(|_| die("argument contains a NUL byte")))
        .collect();

    let interactive = unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    if !interactive {
        exec(&argv);
    }
    if cfg!(target_os = "macos") && lacks_locale(|name| std::env::var_os(name)) {
        std::env::set_var("LC_CTYPE", "UTF-8");
    }
    std::process::exit(run(cols, links, center, &ahead, &argv));
}

/// True when nothing says which character encoding to use (LC_ALL, LC_CTYPE and LANG are
/// all unset or empty), as in a shell started by a macOS app that is not a terminal
/// emulator. There `pbcopy` throws away text that is not ASCII, so a program that copies
/// a selection through it reports success and leaves the clipboard empty. Terminals set a
/// UTF-8 locale for this reason; an explicit choice, even "C", is left alone.
fn lacks_locale(var: impl Fn(&str) -> Option<OsString>) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"].iter().all(|name| var(name).is_none_or(|v| v.is_empty()))
}

struct Options {
    cols: u16,
    links: bool,
    center: bool,
    /// How this program was started, up to the command.
    ahead: Vec<OsString>,
    command: Vec<OsString>,
}

fn parse_args() -> Options {
    let mut args = std::env::args_os().skip(1).peekable();
    let mut cols: Option<String> = None;
    let mut links = true;
    let mut reader = false;
    let mut center = std::env::var_os("TMOD_CENTER").is_some_and(|v| !v.is_empty() && v != "0");

    while let Some(arg) = args.peek() {
        let Some(s) = arg.to_str() else { break };
        match s {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("tmod {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--" => {
                args.next();
                break;
            }
            "--no-links" => {
                links = false;
                args.next();
            }
            "--center" => {
                center = true;
                args.next();
            }
            "-r" | "--reader" => {
                reader = true;
                center = true;
                args.next();
            }
            "-c" | "--cols" => {
                args.next();
                let value = args.next().unwrap_or_else(|| die("--cols needs a value"));
                cols = Some(value.to_string_lossy().into_owned());
            }
            _ if s.starts_with("--cols=") => {
                cols = Some(s["--cols=".len()..].to_string());
                args.next();
            }
            _ if s.starts_with("-c") && s.len() > 2 => {
                cols = Some(s[2..].to_string());
                args.next();
            }
            _ if s.starts_with('-') && s.len() > 1 => die(&format!("unknown option '{s}'")),
            _ => break,
        }
    }

    // The reader's width is its own, whatever the environment says; one asked for by name wins.
    let cols = cols.or_else(|| reader.then(|| READER_COLS.to_string()));
    let cols = match cols.or_else(|| std::env::var("TMOD_COLS").ok()) {
        Some(v) => match v.trim().parse::<u16>() {
            Ok(n) if n > 0 => n,
            _ => die(&format!("invalid column count '{v}'")),
        },
        None => DEFAULT_COLS,
    };

    let command: Vec<OsString> = args.collect();
    if command.is_empty() {
        eprint!("{USAGE}");
        std::process::exit(2);
    }
    let mut ahead: Vec<OsString> = std::env::args_os().collect();
    ahead.truncate(ahead.len() - command.len());
    Options { cols, links, center, ahead, command }
}

fn die(msg: &str) -> ! {
    eprintln!("tmod: {msg}");
    std::process::exit(2);
}

/// Replace this process with the command. Only returns by exiting.
fn exec(argv: &[CString]) -> ! {
    let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    unsafe {
        // Rust ignores SIGPIPE at startup and ignored signals survive exec.
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::execvp(ptrs[0], ptrs.as_ptr());
    }
    let err = std::io::Error::last_os_error();
    eprintln!("tmod: cannot run '{}': {err}", argv[0].to_string_lossy());
    let code = if err.raw_os_error() == Some(libc::ENOENT) { 127 } else { 126 };
    unsafe { libc::_exit(code) }
}

// ---------------------------------------------------------------- signals

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    libc::__error()
}
#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    libc::__errno_location()
}

/// Hand the signal number to the main loop through a pipe.
extern "C" fn on_signal(sig: libc::c_int) {
    unsafe {
        let saved = *errno_ptr();
        let byte = sig as u8;
        libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), &byte as *const u8 as *const _, 1);
        *errno_ptr() = saved;
    }
}

fn install_signal_pipe() -> libc::c_int {
    let mut fds = [0 as libc::c_int; 2];
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            die("cannot create a pipe");
        }
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
        }
        SIGNAL_PIPE.store(fds[1], Ordering::Relaxed);

        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [
            libc::SIGWINCH,
            libc::SIGCHLD,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGUSR1,
            libc::SIGUSR2,
            libc::SIGURG,
        ] {
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
    fds[0]
}

// ---------------------------------------------------------------- terminal size

fn real_winsize() -> libc::winsize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    for fd in [1, 0, 2] {
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
            return ws;
        }
    }
    ws
}

/// The size the child is told about: same height, width capped at `max_cols`.
fn capped(real: libc::winsize, max_cols: u16) -> libc::winsize {
    let mut ws = real;
    if real.ws_col == 0 {
        ws.ws_col = max_cols;
    } else if real.ws_col > max_cols {
        ws.ws_col = max_cols;
        ws.ws_xpixel = scale(real.ws_xpixel as u32, max_cols, real.ws_col) as u16;
    }
    ws
}

/// The width to cap at after a request for one step wider or narrower than `now`, the
/// width in use. Widths sit on multiples of the step, so a width that is not one (the
/// terminal's own, or one asked for by number) is back on them after one request.
fn stepped(now: u16, real_cols: u16, wider: bool) -> u16 {
    if wider {
        let next = (now / WIDTH_STEP).saturating_add(1).saturating_mul(WIDTH_STEP);
        // Not past the terminal's width: the next request for narrower should show.
        if real_cols > 0 { next.min(real_cols) } else { next }
    } else {
        (now.saturating_sub(1) / WIDTH_STEP * WIDTH_STEP).max(NARROWEST).min(now)
    }
}

/// The widest the program may be: the width chosen, or with the cap lifted (`full`) the
/// terminal's own. A terminal that does not say how wide it is leaves the cap on.
fn limit(chosen: u16, full: bool, real_cols: u16) -> u16 {
    if full && real_cols > 0 {
        real_cols
    } else {
        chosen
    }
}

fn scale(pixels: u32, cols: u16, of_cols: u16) -> u32 {
    (pixels as u64 * cols as u64 / of_cols.max(1) as u64) as u32
}

/// How many columns to leave blank on the left so `inner` columns sit in the middle of `outer`.
fn margin(outer: u16, inner: u16) -> u16 {
    outer.saturating_sub(inner) / 2
}

/// How to turn positions the terminal reports into the ones the program expects
/// while its screen is drawn `left` columns in.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Shift {
    left: u32,
    /// How wide the program believes the terminal is.
    width: u32,
    /// Width of one cell in pixels; 0 when the terminal does not say.
    cell_px: u32,
    /// Mouse positions are reported in pixels (mode 1016).
    pixels: bool,
    /// The program asked for the mouse report format that `CSI button;x;y M` belongs to (mode 1015).
    urxvt: bool,
    /// The program gets mouse reports in the original three byte format.
    x10: bool,
    /// Cursor position reports the program is waiting for.
    reports_due: u32,
}

impl Shift {
    /// A click in the margin counts as one on the nearest column, as it does in a terminal's own padding.
    fn column(&self, col: u32) -> u32 {
        col.saturating_sub(self.left).clamp(1, self.width)
    }

    fn mouse_x(&self, x: u32) -> Option<u32> {
        if !self.pixels {
            return Some(self.column(x));
        }
        (self.cell_px > 0).then(|| x.saturating_sub(self.left * self.cell_px).clamp(1, self.width * self.cell_px))
    }
}

/// Rewrite what the terminal reports on stdin, so the program sees the geometry it was given.
///
/// The width is capped in the three size reports: `CSI 8;rows;cols t` (text area in
/// cells), `CSI 4;height;width t` (text area in pixels) and `CSI 48;rows;cols;h;w t`
/// (in-band resize notification). With a `shift`, columns are moved back in mouse
/// reports and in cursor position reports the program asked for.
///
/// Returns how much of `input` was dealt with. A mouse report cut off by the end of the
/// read is left for the next one. Anything else cut off is passed through as it is,
/// because holding back a lone ESC would delay the Escape key.
fn translate_input(input: &[u8], max_cols: u16, real_cols: u16, mut shift: Option<&mut Shift>, out: &mut Vec<u8>) -> usize {
    let mut i = 0;
    while i < input.len() {
        if input[i] != 0x1b || input.get(i + 1) != Some(&b'[') {
            out.push(input[i]);
            i += 1;
            continue;
        }
        let marker = input.get(i + 2).copied().filter(|b| matches!(b, b'<' | b'?'));
        let start = i + 2 + marker.is_some() as usize;
        let mut end = start;
        while end < input.len() && (input[end].is_ascii_digit() || input[end] == b';') {
            end += 1;
        }
        let moving = shift.as_deref().is_some_and(|s| s.left > 0);
        let last = match input.get(end) {
            Some(&b) if (0x40..=0x7e).contains(&b) => b,
            None if marker == Some(b'<') && moving => return i,
            _ => {
                // Not a whole sequence: emit the two introducer bytes and rescan the rest.
                out.extend_from_slice(&input[i..i + 2]);
                i += 2;
                continue;
            }
        };
        let params: Option<Vec<u32>> = std::str::from_utf8(&input[start..end])
            .ok()
            .and_then(|text| text.split(';').map(|p| p.parse().ok()).collect());
        let params = params.unwrap_or_default();

        let rewritten: Option<Vec<u32>> = match (marker, last, shift.as_deref_mut()) {
            (None, b't', _) => rewrite_report(&params, max_cols, real_cols),
            (Some(b'<'), b'M' | b'm', Some(s)) if moving && params.len() == 3 => {
                s.mouse_x(params[1]).map(|x| vec![params[0], x, params[2]])
            }
            (None, b'M', Some(s)) if moving && s.urxvt && params.len() == 3 => {
                Some(vec![params[0], s.column(params[1]), params[2]])
            }
            (None, b'M', Some(s)) if moving && s.x10 && params.is_empty() && input.len() >= end + 4 => {
                // Button, column and row follow as one byte each, offset by 32.
                let column = s.column((input[end + 2] as u32).saturating_sub(32));
                out.extend_from_slice(&[0x1b, b'[', b'M', input[end + 1], (column + 32).min(255) as u8, input[end + 3]]);
                i = end + 4;
                continue;
            }
            (None, b'R', Some(s)) if s.reports_due > 0 && params.len() == 2 => {
                s.reports_due -= 1;
                moving.then(|| vec![params[0], s.column(params[1])])
            }
            (Some(b'?'), b'R', Some(s)) if moving && matches!(params.len(), 2 | 3) => {
                let mut moved = params.clone();
                moved[1] = s.column(params[1]);
                Some(moved)
            }
            _ => None,
        };
        match rewritten {
            Some(params) => {
                let joined: Vec<String> = params.iter().map(u32::to_string).collect();
                out.extend_from_slice(b"\x1b[");
                out.extend(marker);
                out.extend_from_slice(joined.join(";").as_bytes());
                out.push(last);
            }
            None => out.extend_from_slice(&input[i..end + 1]),
        }
        i = end + 1;
    }
    input.len()
}

fn rewrite_report(params: &[u32], max_cols: u16, real_cols: u16) -> Option<Vec<u32>> {
    let mut p = params.to_vec();
    let max = max_cols as u32;
    match (p.first().copied(), p.len()) {
        (Some(8), 3) if p[2] > max => p[2] = max,
        (Some(48), 5) if p[2] > max => {
            p[4] = scale(p[4], max_cols, p[2].min(u16::MAX as u32) as u16);
            p[2] = max;
        }
        (Some(4), 3) if real_cols > max_cols => p[2] = scale(p[2], max_cols, real_cols),
        _ => return None,
    }
    Some(p)
}

// ---------------------------------------------------------------- the relay

fn set_termios(termios: &libc::termios) {
    unsafe {
        libc::tcsetattr(0, libc::TCSADRAIN, termios);
    }
}

/// Write everything, waiting out EINTR and a non-blocking stdout.
fn write_all(fd: libc::c_int, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const _, data.len()) };
        if n > 0 {
            data = &data[n as usize..];
            continue;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN) => unsafe {
                let mut set: libc::fd_set = std::mem::zeroed();
                libc::FD_SET(fd, &mut set);
                libc::select(fd + 1, std::ptr::null_mut(), &mut set, std::ptr::null_mut(), std::ptr::null_mut());
            },
            _ => return false,
        }
    }
    true
}

/// Wait until `fd` has something to read, or the time is up.
fn readable_within(fd: libc::c_int, wait: Duration) -> bool {
    unsafe {
        let mut set: libc::fd_set = std::mem::zeroed();
        libc::FD_SET(fd, &mut set);
        let mut tv = libc::timeval { tv_sec: 0, tv_usec: wait.as_micros().min(999_999) as libc::suseconds_t };
        libc::select(fd + 1, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), &mut tv) > 0
    }
}

/// Find a cursor position report, `CSI row ; col R`: (start, end, row, col), 1-based as sent.
fn find_cursor_report(buf: &[u8]) -> Option<(usize, usize, usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b'[' {
            let mut end = i + 2;
            while end < buf.len() && (buf[end].is_ascii_digit() || buf[end] == b';') {
                end += 1;
            }
            if buf.get(end) == Some(&b'R') {
                let text = std::str::from_utf8(&buf[i + 2..end]).unwrap_or("");
                if let Some((row, col)) = text.split_once(';') {
                    if let (Ok(row), Ok(col)) = (row.parse::<usize>(), col.parse::<usize>()) {
                        return Some((i, end + 1, row, col));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Ask the terminal where its cursor is. Anything else that arrives meanwhile
/// is keyboard input and goes to `typed`.
fn query_cursor(typed: &mut Vec<u8>) -> Option<(usize, usize)> {
    if !write_all(1, b"\x1b[6n") {
        return None;
    }
    let deadline = Instant::now() + CURSOR_REPLY_WAIT;
    let mut got: Vec<u8> = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        if let Some((start, end, row, col)) = find_cursor_report(&got) {
            typed.extend_from_slice(&got[..start]);
            typed.extend_from_slice(&got[end..]);
            return Some((row.max(1) - 1, col.max(1) - 1));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || !readable_within(0, left) {
            break;
        }
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
    }
    typed.extend_from_slice(&got);
    None
}

/// A picture of the terminal's screen, and the two things done with it.
struct View {
    /// What the terminal is showing, worked out from the bytes it has been sent.
    screen: screen::Screen,
    linker: Option<links::Linker>,
    center: Option<center::Center>,
    /// Output has arrived since the screen was last checked for wrapped URLs.
    dirty: bool,
    /// The terminal has not answered our cursor request yet; the answer must not reach the child.
    reply_due: Option<Instant>,
    /// Output on its way to the terminal that is waiting for more to go with it (see `show`).
    held: Vec<u8>,
}

impl View {
    /// Send the program's output to the terminal. `more_coming`: the program is in the
    /// middle of a burst, so the end of this piece can go out with the next.
    fn show(&mut self, data: &[u8], more_coming: bool) -> bool {
        self.dirty = self.linker.is_some();
        match &mut self.center {
            Some(center) => {
                center.feed(data, &mut self.screen, &mut self.held);
                // Centering makes the output a little longer than what was read: a full
                // read no longer fits in one piece of the terminal's pty, and its last few
                // bytes would cost the terminal a second read, and a second wait, every
                // time. Writing whole pieces and keeping the rest for the next one halves
                // the traffic while output is pouring out.
                let ready = match more_coming {
                    true => self.held.len() / PTY_BLOCK * PTY_BLOCK,
                    false => self.held.len(),
                };
                let sent = write_all(1, &self.held[..ready]);
                self.held.drain(..ready);
                sent
            }
            None => {
                let sent = write_all(1, data);
                self.screen.feed(data);
                sent
            }
        }
    }

    /// Send what `show` kept back.
    fn flush(&mut self) -> bool {
        let sent = self.held.is_empty() || write_all(1, &self.held);
        self.held.clear();
        sent
    }

    /// Re-link wrapped URLs. `width` is how wide the program believes the terminal is.
    fn patch(&mut self, width: u16) -> bool {
        self.dirty = false;
        if !self.flush() {
            return false;
        }
        let Some(linker) = &mut self.linker else { return true };
        let left = self.center.as_ref().map_or(0, |c| c.left());
        let patch = linker.patch(&mut self.screen, left + width as usize);
        patch.is_empty() || write_all(1, &patch)
    }

    /// The terminal changed size, or something else drew on it behind our back.
    /// Returns whether the program's screen is now drawn somewhere else.
    fn resize(&mut self, real: libc::winsize, child: libc::winsize) -> bool {
        self.flush();
        self.screen.resize(real.ws_row as usize, real.ws_col as usize);
        let Some(center) = &mut self.center else { return false };
        let left = margin(real.ws_col, child.ws_col) as usize;
        let mut out = Vec::new();
        let moved = center.resize(child.ws_row as usize, child.ws_col as usize, left, &mut self.screen, &mut out);
        write_all(1, &out);
        moved
    }

    fn shift(&mut self, real: libc::winsize) -> Option<Shift> {
        let center = self.center.as_mut()?;
        let reports_due = center.reports_due();
        let inner = center.inner();
        let sgr = inner.mouse_mode(1006) || inner.mouse_mode(1016);
        let tracking = [9, 1000, 1002, 1003].iter().any(|&mode| inner.mouse_mode(mode));
        Some(Shift {
            left: center.left() as u32,
            width: center.width() as u32,
            cell_px: (real.ws_xpixel / real.ws_col.max(1)) as u32,
            pixels: inner.mouse_mode(1016),
            urxvt: inner.mouse_mode(1015) && !sgr,
            x10: tracking && !sgr && !inner.mouse_mode(1015) && !inner.mouse_mode(1005),
            reports_due,
        })
    }
}

/// Tell the program its size. While `nudged`, one row less than it really has.
fn set_child_size(master: libc::c_int, size: libc::winsize, nudged: bool) {
    let mut told = size;
    if nudged && told.ws_row > 1 {
        told.ws_row -= 1;
    }
    unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &told) };
}

fn run(mut chosen: u16, want_links: bool, want_center: bool, ahead: &[OsString], argv: &[CString]) -> i32 {
    let mut saved_termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut saved_termios) } != 0 {
        exec(argv);
    }
    let mut real = real_winsize();
    // SIGURG lifts the cap (`full`) and puts it back; `chosen` is the width it comes back to.
    let mut full = false;
    let mut max_cols = chosen;
    let mut child_size = capped(real, max_cols);

    let signal_fd = install_signal_pipe();

    let mut raw = saved_termios;
    unsafe { libc::cfmakeraw(&mut raw) };
    set_termios(&raw);

    let mut to_child: Vec<u8> = Vec::new();
    let mut view = ((want_links || want_center) && real.ws_row > 0 && real.ws_col > 0).then(|| View {
        screen: screen::Screen::new(real.ws_row as usize, real.ws_col as usize),
        linker: want_links.then(links::Linker::default),
        center: want_center.then(|| {
            let left = margin(real.ws_col, child_size.ws_col) as usize;
            center::Center::new(child_size.ws_row as usize, child_size.ws_col as usize, left)
        }),
        dirty: false,
        reply_due: None,
        held: Vec::new(),
    });
    if let Some(v) = &mut view {
        let mut typed = Vec::new();
        match query_cursor(&mut typed) {
            Some((row, col)) => {
                v.screen.set_cursor(row, col);
                if let Some(center) = &mut v.center {
                    center.start_at(col);
                }
            }
            None => v.reply_due = Some(Instant::now() + Duration::from_secs(3)),
        }
        translate_input(&typed, max_cols, real.ws_col, None, &mut to_child);
        if let Some(center) = &mut v.center {
            let mut out = Vec::new();
            center.pin(&mut v.screen, &mut out);
            write_all(1, &out);
        }
    }

    // The terminal's token is for us. The program reports to us, with a token of ours,
    // or to nobody.
    let mut resume = resume::Relay::for_this_program(ahead);
    match &resume {
        Some(relay) => std::env::set_var(resume::TOKEN_VAR, relay.token()),
        None => std::env::remove_var(resume::TOKEN_VAR),
    }

    let mut master: libc::c_int = -1;
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            &saved_termios as *const _ as *mut _,
            &child_size as *const _ as *mut _,
        )
    };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        set_termios(&saved_termios);
        die(&format!("cannot create a pty: {err}"));
    }
    if pid == 0 {
        unsafe {
            for sig in [
                libc::SIGWINCH,
                libc::SIGCHLD,
                libc::SIGTERM,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGUSR1,
                libc::SIGUSR2,
                libc::SIGURG,
            ] {
                libc::signal(sig, libc::SIG_DFL);
            }
        }
        exec(argv);
    }
    if let Some(relay) = &mut resume {
        relay.set_child(pid as u32);
    }
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK);
    }

    let mut buf = vec![0u8; 64 * 1024];
    // The start of a mouse report whose end has not been read yet.
    let mut cut_off: Vec<u8> = Vec::new();
    // Until when the program is told a size one row short, so that it redraws.
    let mut nudge_until: Option<Instant> = None;
    let mut stdin_open = true;
    let mut exit_code: Option<i32> = None;
    let mut exited_at: Option<Instant> = None;
    // When the child stopped, until we have stopped with it.
    let mut stopped_at: Option<Instant> = None;
    let mut last_output = Instant::now();

    'relay: loop {
        let mut readable: libc::fd_set = unsafe { std::mem::zeroed() };
        let mut writable: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_SET(master, &mut readable);
            libc::FD_SET(signal_fd, &mut readable);
            if stdin_open && to_child.len() < INPUT_QUEUE_LIMIT {
                libc::FD_SET(0, &mut readable);
            }
            if !to_child.is_empty() {
                libc::FD_SET(master, &mut writable);
            }
        }
        // Three things happen on a timer rather than on input: re-linking once
        // output goes quiet, telling the program its true size again after a
        // nudge, and giving up on a pty that a grandchild keeps open after
        // the child itself has exited.
        let mut wait: Option<Duration> = None;
        if let Some(at) = exited_at {
            wait = Some(EXIT_DRAIN.saturating_sub(last_output.max(at).elapsed()));
        }
        if let Some(at) = stopped_at {
            let left = STOP_DRAIN.saturating_sub(at.elapsed());
            wait = Some(wait.map_or(left, |w| w.min(left)));
        }
        if view.as_ref().is_some_and(|v| v.dirty) {
            let idle = PATCH_IDLE.saturating_sub(last_output.elapsed());
            wait = Some(wait.map_or(idle, |w| w.min(idle)));
        }
        if let Some(until) = nudge_until {
            let left = until.saturating_duration_since(Instant::now());
            wait = Some(wait.map_or(left, |w| w.min(left)));
        }
        if view.as_ref().is_some_and(|v| !v.held.is_empty()) {
            let left = OUTPUT_HOLD.saturating_sub(last_output.elapsed());
            wait = Some(wait.map_or(left, |w| w.min(left)));
        }
        let mut tv = wait.map(|w| libc::timeval { tv_sec: 0, tv_usec: w.as_micros() as libc::suseconds_t });
        let timeout = tv.as_mut().map_or(std::ptr::null_mut(), |tv| tv as *mut _);
        let ready = unsafe {
            libc::select(master.max(signal_fd) + 1, &mut readable, &mut writable, std::ptr::null_mut(), timeout)
        };
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }

        if unsafe { libc::FD_ISSET(signal_fd, &readable) } {
            let mut sigs = [0u8; 64];
            let n = unsafe { libc::read(signal_fd, sigs.as_mut_ptr() as *mut _, sigs.len()) };
            for &sig in &sigs[..n.max(0) as usize] {
                match sig as libc::c_int {
                    sig @ (libc::SIGWINCH | libc::SIGUSR1 | libc::SIGUSR2 | libc::SIGURG) => {
                        real = real_winsize();
                        let before = child_size;
                        // A new width is a new size for the program, as a new window is.
                        match sig {
                            libc::SIGURG => full = !full,
                            // It is as wide as the terminal already.
                            libc::SIGUSR1 if full => {}
                            libc::SIGUSR1 | libc::SIGUSR2 => {
                                full = false;
                                chosen = stepped(before.ws_col, real.ws_col, sig == libc::SIGUSR1);
                            }
                            _ => {}
                        }
                        max_cols = limit(chosen, full, real.ws_col);
                        child_size = capped(real, max_cols);
                        let moved = view.as_mut().is_some_and(|v| v.resize(real, child_size));
                        let same_size = (before.ws_row, before.ws_col) == (child_size.ws_row, child_size.ws_col);
                        if moved && same_size && child_size.ws_row > 1 {
                            // Its screen is somewhere else now, but a program only
                            // redraws when its size changes.
                            nudge_until = Some(Instant::now() + REDRAW_NUDGE);
                        }
                        set_child_size(master, child_size, nudge_until.is_some());
                    }
                    libc::SIGCHLD => {
                        let mut status = 0;
                        let reaped = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) };
                        if reaped != pid {
                            continue;
                        }
                        if libc::WIFSTOPPED(status) {
                            // The child suspended itself (Ctrl-Z). We stop too, once
                            // what it wrote before stopping has been shown.
                            stopped_at = Some(Instant::now());
                        } else if libc::WIFEXITED(status) {
                            exit_code = Some(libc::WEXITSTATUS(status));
                            exited_at = Some(Instant::now());
                            stopped_at = None;
                        } else if libc::WIFSIGNALED(status) {
                            exit_code = Some(128 + libc::WTERMSIG(status));
                            exited_at = Some(Instant::now());
                            stopped_at = None;
                        }
                    }
                    other => unsafe {
                        libc::kill(pid, other);
                    },
                }
            }
        }

        if unsafe { libc::FD_ISSET(master, &readable) } {
            let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n > 0 {
                let data = &buf[..n as usize];
                let data = match &mut resume {
                    Some(relay) => relay.pass(data),
                    None => data,
                };
                let sent = match &mut view {
                    // A read this full means the program had more to say than fitted.
                    Some(v) => v.show(data, data.len() >= PTY_BLOCK),
                    None => write_all(1, data),
                };
                if !sent {
                    break 'relay;
                }
                last_output = Instant::now();
            } else {
                let errno = std::io::Error::last_os_error().raw_os_error();
                if n == 0 || !matches!(errno, Some(libc::EAGAIN) | Some(libc::EINTR)) {
                    break 'relay; // EOF (EIO on Linux): every process on the pty is gone
                }
            }
        }

        if unsafe { libc::FD_ISSET(0, &readable) } {
            let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n > 0 {
                let mut data = std::mem::take(&mut cut_off);
                data.extend_from_slice(&buf[..n as usize]);
                if let Some(v) = &mut view {
                    // Our own late cursor report, unless the child has started asking for its own.
                    if v.reply_due.is_some_and(|due| Instant::now() < due) && v.screen.cpr_queries == 0 {
                        if let Some((start, end, _, _)) = find_cursor_report(&data) {
                            data.drain(start..end);
                            v.reply_due = None;
                        }
                    } else {
                        v.reply_due = None;
                    }
                }
                let mut shift = view.as_mut().and_then(|v| v.shift(real));
                let due = shift.map_or(0, |s| s.reports_due);
                let used = translate_input(&data, max_cols, real.ws_col, shift.as_mut(), &mut to_child);
                cut_off.extend_from_slice(&data[used..]);
                if let (Some(s), Some(center)) = (shift, view.as_mut().and_then(|v| v.center.as_mut())) {
                    center.reports_answered(due - s.reports_due);
                }
            } else if n == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                stdin_open = false;
            }
        }

        if !to_child.is_empty() {
            let n = unsafe { libc::write(master, to_child.as_ptr() as *const _, to_child.len()) };
            if n > 0 {
                to_child.drain(..n as usize);
            }
        }

        if let Some(v) = &mut view {
            if !v.held.is_empty() && last_output.elapsed() >= OUTPUT_HOLD && !v.flush() {
                break;
            }
            if v.dirty && last_output.elapsed() >= PATCH_IDLE && !v.patch(child_size.ws_col) {
                break;
            }
        }
        if nudge_until.is_some_and(|until| Instant::now() >= until) {
            nudge_until = None;
            set_child_size(master, child_size, false);
        }
        if stopped_at.is_some_and(|at| at.elapsed() >= STOP_DRAIN) {
            stopped_at = None;
            // Give the terminal back and stop, so the shell's job control sees it.
            if let Some(v) = &mut view {
                v.flush();
            }
            set_termios(&saved_termios);
            unsafe { libc::kill(libc::getpid(), libc::SIGSTOP) };
            set_termios(&raw);
            real = real_winsize();
            max_cols = limit(chosen, full, real.ws_col);
            child_size = capped(real, max_cols);
            if let Some(v) = &mut view {
                // The shell drew on the terminal while we were stopped.
                v.resize(real, child_size);
            }
            set_child_size(master, child_size, nudge_until.is_some());
            unsafe { libc::kill(-pid, libc::SIGCONT) };
        }
        if exited_at.is_some_and(|at| last_output.max(at).elapsed() >= EXIT_DRAIN) {
            break;
        }
    }

    let rest = resume.as_mut().map_or(Vec::new(), |relay| relay.rest());
    if !rest.is_empty() {
        match &mut view {
            Some(v) => v.show(&rest, false),
            None => write_all(1, &rest),
        };
    }
    if let Some(v) = &mut view {
        v.flush();
        if v.dirty {
            v.patch(child_size.ws_col);
        }
        // A program that ends at the start of a line leaves the shell at the start of one.
        if v.center.as_ref().is_some_and(|c| c.left() > 0 && c.inner().column() == 0) {
            write_all(1, b"\r");
        }
    }
    set_termios(&saved_termios);
    unsafe { libc::close(master) }; // hangs up anything still attached to the pty

    exit_code.unwrap_or_else(|| {
        let mut status = 0;
        loop {
            let reaped = unsafe { libc::waitpid(pid, &mut status, 0) };
            if reaped == pid || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
        if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            libc::WEXITSTATUS(status)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(input: &[u8], max: u16, real: u16) -> Vec<u8> {
        let mut out = Vec::new();
        assert_eq!(translate_input(input, max, real, None, &mut out), input.len());
        out
    }

    /// As a program 80 columns wide drawn 60 columns in sees it.
    fn shifted(input: &[u8], mut shift: Shift) -> (Vec<u8>, usize, Shift) {
        shift.left = 60;
        shift.width = 80;
        let mut out = Vec::new();
        let used = translate_input(input, 80, 200, Some(&mut shift), &mut out);
        (out, used, shift)
    }

    #[test]
    fn mouse_reports_are_moved_back_and_kept_inside() {
        let plain = Shift::default();
        assert_eq!(shifted(b"\x1b[<0;70;5M\x1b[<0;70;5m", plain).0, b"\x1b[<0;10;5M\x1b[<0;10;5m");
        // In the margins: the nearest column of the program's screen.
        assert_eq!(shifted(b"\x1b[<32;3;5M\x1b[<65;190;9M", plain).0, b"\x1b[<32;1;5M\x1b[<65;80;9M");
        // In pixels, with cells 10 wide.
        let pixels = Shift { pixels: true, cell_px: 10, ..plain };
        assert_eq!(shifted(b"\x1b[<0;655;40M\x1b[<0;5;40M", pixels).0, b"\x1b[<0;55;40M\x1b[<0;1;40M");
        assert_eq!(shifted(b"\x1b[<0;655;40M", Shift { pixels: true, ..plain }).0, b"\x1b[<0;655;40M");
        // The older formats, only when the program asked for them.
        assert_eq!(shifted(b"\x1b[0;70;5M", Shift { urxvt: true, ..plain }).0, b"\x1b[0;10;5M");
        assert_eq!(shifted(b"\x1b[0;70;5M", plain).0, b"\x1b[0;70;5M");
        assert_eq!(shifted(b"\x1b[M \x66\x25a", Shift { x10: true, ..plain }).0, b"\x1b[M \x2a\x25a");
        assert_eq!(shifted(b"\x1b[M \x66\x25", plain).0, b"\x1b[M \x66\x25");
    }

    #[test]
    fn a_mouse_report_cut_in_two_waits_for_its_other_half() {
        let (out, used, _) = shifted(b"ab\x1b[<0;7", Shift::default());
        assert_eq!((&out[..], used), (&b"ab"[..], 2));
        // Other sequences, and a lone escape, are not held back.
        for input in [&b"\x1b"[..], b"\x1b[", b"\x1b[1;5", b"\x1b[?12"] {
            assert_eq!(shifted(input, Shift::default()), (input.to_vec(), input.len(), shifted(b"", Shift::default()).2));
        }
        assert_eq!(cap(b"ab\x1b[<0;7", 80, 200), b"ab\x1b[<0;7");
    }

    #[test]
    fn cursor_reports_are_moved_back_only_when_asked_for() {
        let asked = Shift { reports_due: 1, ..Shift::default() };
        let (out, _, after) = shifted(b"\x1b[5;70R\x1b[1;5R", asked);
        // The second one is Ctrl+F3, which looks the same.
        assert_eq!((&out[..], after.reports_due), (&b"\x1b[5;10R\x1b[1;5R"[..], 0));
        assert_eq!(shifted(b"\x1b[5;70R", Shift::default()).0, b"\x1b[5;70R");
        assert_eq!(shifted(b"\x1b[?5;70R\x1b[?5;200;1R", Shift::default()).0, b"\x1b[?5;10R\x1b[?5;80;1R");
        // Without a margin the report is right as it is, but still counted.
        let mut none = Shift { reports_due: 1, width: 80, ..Shift::default() };
        let mut out = Vec::new();
        translate_input(b"\x1b[5;70R", 80, 80, Some(&mut none), &mut out);
        assert_eq!((&out[..], none.reports_due), (&b"\x1b[5;70R"[..], 0));
    }

    #[test]
    fn margin_splits_the_spare_columns() {
        assert_eq!((margin(200, 80), margin(81, 80), margin(80, 80), margin(60, 80)), (60, 0, 0, 0));
    }

    #[test]
    fn locale_is_missing_only_when_nothing_names_one() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v))
        };
        assert!(lacks_locale(env(&[])));
        assert!(lacks_locale(env(&[("LANG", ""), ("LC_MESSAGES", "ko_KR.UTF-8")])));
        assert!(!lacks_locale(env(&[("LANG", "ko_KR.UTF-8")])));
        assert!(!lacks_locale(env(&[("LC_CTYPE", "UTF-8")])));
        assert!(!lacks_locale(env(&[("LC_ALL", "C")])));
    }

    #[test]
    fn caps_cell_size_report() {
        assert_eq!(cap(b"\x1b[8;50;200t", 80, 200), b"\x1b[8;50;80t");
    }

    #[test]
    fn caps_in_band_resize_and_scales_pixels() {
        assert_eq!(cap(b"\x1b[48;50;200;1000;2000t", 80, 200), b"\x1b[48;50;80;1000;800t");
    }

    #[test]
    fn scales_pixel_size_report() {
        assert_eq!(cap(b"\x1b[4;1000;2000t", 80, 200), b"\x1b[4;1000;800t");
    }

    #[test]
    fn leaves_narrow_reports_and_other_input_alone() {
        for input in [
            &b"\x1b[8;50;60t"[..],
            b"hello\x1b[A\x1b[1;5C",
            b"\x1b",
            b"\x1b[",
            b"\x1b[8;50;200",
            b"\x1b\x1b[8;1t",
            b"\x1b[<0;150;10M",
            b"\x1b[150;10R",
        ] {
            assert_eq!(cap(input, 80, 200), input);
        }
    }

    #[test]
    fn rewrites_a_report_between_keystrokes() {
        assert_eq!(cap(b"a\x1b[8;50;200tb\x1b[B", 80, 200), b"a\x1b[8;50;80tb\x1b[B");
    }

    #[test]
    fn a_step_is_to_the_next_multiple_within_bounds() {
        // (width in use, terminal's width) -> (one step wider, one step narrower)
        for (now, real, wider, narrower) in [
            (100, 200, 110, 90),
            (85, 200, 90, 80),
            (190, 200, 200, 180),
            (195, 200, 200, 190),
            (200, 200, 200, 190),
            (137, 137, 137, 130),
            (30, 200, 40, 20),
            (20, 200, 30, 20),
            (12, 12, 12, 12),
            (100, 0, 110, 90),
            (u16::MAX, 0, u16::MAX, 65530),
        ] {
            assert_eq!((stepped(now, real, true), stepped(now, real, false)), (wider, narrower), "{now} of {real}");
        }
    }

    #[test]
    fn a_lifted_cap_is_the_terminals_width() {
        assert_eq!(limit(100, false, 200), 100);
        assert_eq!(limit(100, true, 200), 200);
        assert_eq!(limit(100, true, 60), 60);
        // A terminal that does not say how wide it is.
        assert_eq!(limit(100, true, 0), 100);
    }

    #[test]
    fn capped_keeps_height_and_scales_pixel_width() {
        let real = libc::winsize { ws_row: 50, ws_col: 200, ws_xpixel: 2000, ws_ypixel: 1000 };
        let ws = capped(real, 80);
        assert_eq!((ws.ws_row, ws.ws_col, ws.ws_xpixel, ws.ws_ypixel), (50, 80, 800, 1000));
        let narrow = capped(libc::winsize { ws_col: 60, ..real }, 80);
        assert_eq!((narrow.ws_col, narrow.ws_xpixel), (60, 2000));
    }
}
