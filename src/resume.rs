//! The Program Resume Protocol (OSC 7577), passed on.
//!
//! A terminal that can start programs again after a restart hands the programs in it a
//! token, in `OSC7577_TOKEN`. A program signs a report of the command that brings it back
//! and names the process the command stands for. The terminal believes that only of a
//! process on its own pty. The program in here is on ours, so its report would be turned
//! down, and its command would leave this wrapper out anyway.
//!
//! So this is a terminal to the program and a program to the terminal. The program gets a
//! token of ours in place of the terminal's. A report it signs with that is taken out of
//! its output, and one about this process is put in its place: the same command with our
//! own command line in front of it, signed with the terminal's token.
//!
//! <https://www.superlogical.com/rex/docs/build/program-resume>

use std::ffi::OsString;
use std::io::Read;

/// Where a terminal leaves its token, and where the program looks for ours.
pub const TOKEN_VAR: &str = "OSC7577_TOKEN";

const START: &[u8] = b"\x1b]7577;";
/// A report that has not ended after this much is not waited for any longer.
const LONGEST: usize = 8192;
/// How far a report's time may be from ours, in seconds.
const WINDOW: u64 = 60;
/// The keys a report may ask the terminal to know (`need`).
const KNOWN: [&str; 7] = ["pid", "time", "mac", "argv", "cwd", "clear", "need"];

pub struct Relay {
    /// The terminal's token. It signs what we send and goes nowhere else.
    theirs: String,
    /// The token the program is given.
    ours: String,
    /// Our own command line up to the program's, as `argv` elements.
    ahead: String,
    pid: u32,
    child: u32,
    /// The start of a report whose end has not been read yet.
    cut_off: Vec<u8>,
    out: Vec<u8>,
    /// The time in the last report taken from the program.
    latest: u64,
    /// The terminal holds a record of ours.
    reported: bool,
}

impl Relay {
    /// `ahead`: how this program was started, up to the command it runs. None when the
    /// terminal gave no token, or when there is no reporting such a command line.
    pub fn for_this_program(ahead: &[OsString]) -> Option<Relay> {
        let theirs = std::env::var(TOKEN_VAR).ok()?;
        let mut words = ahead.iter().map(|word| word.to_str().map(str::to_string)).collect::<Option<Vec<_>>>()?;
        let program = words.first_mut()?;
        if program.contains('/') && !program.starts_with('/') {
            // Started by a path from where the shell was. The report has to say where that is.
            *program = std::env::current_exe().ok()?.to_str()?.to_string();
        }
        Relay::new(theirs, fresh_token()?, &words, std::process::id())
    }

    fn new(theirs: String, ours: String, ahead: &[String], pid: u32) -> Option<Relay> {
        let reportable = ahead.first().is_some_and(|program| is_program(program)) && ahead.iter().all(|word| is_text(word));
        if !is_token(&theirs) || !reportable {
            return None;
        }
        let ahead = ahead.iter().map(|word| base64(word.as_bytes())).collect::<Vec<_>>().join(",");
        Some(Relay { theirs, ours, ahead, pid, child: 0, cut_off: Vec::new(), out: Vec::new(), latest: 0, reported: false })
    }

    /// The token for the program's environment.
    pub fn token(&self) -> &str {
        &self.ours
    }

    /// The process a report has to be about: the one the command line starts.
    pub fn set_child(&mut self, pid: u32) {
        self.child = pid;
    }

    /// The program's output with its reports replaced by ours.
    pub fn pass<'a>(&'a mut self, data: &'a [u8]) -> &'a [u8] {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.pass_at(data, now)
    }

    /// What `pass` is still holding when the program's output ends: the start of
    /// something that could have been a report and never got that far.
    pub fn rest(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.cut_off);
        if rest.len() < START.len() { rest } else { Vec::new() }
    }

    fn pass_at<'a>(&'a mut self, data: &'a [u8], now: u64) -> &'a [u8] {
        if self.cut_off.is_empty() && find_start(data).is_none() {
            return data;
        }
        let mut all = std::mem::take(&mut self.cut_off);
        all.extend_from_slice(data);
        self.out.clear();
        let mut rest = &all[..];
        loop {
            let Some((at, whole)) = find_start(rest) else {
                self.out.extend_from_slice(rest);
                break;
            };
            self.out.extend_from_slice(&rest[..at]);
            rest = &rest[at..];
            if !whole {
                self.cut_off = rest.to_vec();
                break;
            }
            let body = &rest[START.len()..];
            match body.iter().position(|&b| matches!(b, 0x07 | 0x18 | 0x1a | 0x1b)) {
                Some(end) if body[end] == 0x07 => {
                    self.report(&body[..end], now);
                    rest = &body[end + 1..];
                }
                Some(end) if body[end] == 0x1b && body.get(end + 1) == Some(&b'\\') => {
                    self.report(&body[..end], now);
                    rest = &body[end + 2..];
                }
                // Called off, by CAN, SUB or the start of another sequence: not a report.
                Some(end) if body[end] != 0x1b || end + 1 < body.len() => {
                    let kept = START.len() + end + (body[end] != 0x1b) as usize;
                    self.out.extend_from_slice(&rest[..kept]);
                    rest = &rest[kept..];
                }
                _ if rest.len() > LONGEST => {
                    // Longer than a report gets here. The terminal can make of it what it will.
                    self.out.extend_from_slice(rest);
                    break;
                }
                _ => {
                    self.cut_off = rest.to_vec();
                    break;
                }
            }
        }
        &self.out
    }

    /// One report from the program. One that is not signed with our token, or not made
    /// just now, changes nothing. One that is but breaks a rule takes our record with it.
    fn report(&mut self, body: &[u8], now: u64) {
        let Ok(body) = std::str::from_utf8(body) else { return };
        let Some(at) = body.len().checked_sub(64).filter(|&at| body.is_char_boundary(at)) else { return };
        let (Some(said), mac) = (body[..at].strip_suffix(":mac="), &body[at..]) else { return };
        if mac != signed(said, &self.ours) {
            return;
        }
        let pairs: Vec<Option<(&str, &str)>> = said
            .split(':')
            .map(|pair| pair.split_once('=').filter(|(key, value)| is_key(key) && is_value(value)))
            .collect();
        let named = |key: &str| pairs.iter().flatten().find(|(k, _)| *k == key).and_then(|(_, value)| number(value));
        let Some(time) = named("time") else { return };
        let about_the_child = named("pid") == Some(self.child as u64);
        if time.abs_diff(now) > WINDOW || about_the_child && time < self.latest {
            return;
        }
        if !about_the_child {
            // Something the program started, and not what our command line brings back.
            return;
        }
        match self.sent_on(&pairs) {
            Some((rest, record)) => {
                self.latest = time;
                self.reported = record;
                self.send(&rest, now);
            }
            None if self.reported => {
                self.reported = false;
                self.send("clear=1", now);
            }
            None => {}
        }
    }

    /// What a well-formed report turns into, less the process and the time, and whether it
    /// leaves a record behind.
    fn sent_on(&self, pairs: &[Option<(&str, &str)>]) -> Option<(String, bool)> {
        let pairs = pairs.iter().copied().collect::<Option<Vec<_>>>()?;
        let count = |key: &str| pairs.iter().filter(|(k, _)| *k == key).count();
        let once = pairs.iter().all(|(key, _)| count(key) == 1);
        if !once || count("pid") != 1 || count("argv") + count("clear") != 1 {
            return None;
        }
        let mut rest = Vec::new();
        for &(key, value) in &pairs {
            match key {
                "argv" => {
                    let mut words = value.split(',').map(text);
                    if !is_program(&words.next()??) || !words.all(|word| word.is_some()) {
                        return None;
                    }
                    rest.push(format!("argv={},{value}", self.ahead));
                }
                "cwd" if text(value)?.starts_with('/') => rest.push(format!("cwd={value}")),
                "clear" if value == "1" => rest.push("clear=1".to_string()),
                "need" if value.split(',').all(|key| KNOWN.contains(&key)) => rest.push(format!("need={value}")),
                "cwd" | "clear" | "need" => return None,
                // The process and the time are ours to give. A key we do not know means nothing here.
                _ => {}
            }
        }
        Some((rest.join(":"), count("argv") == 1))
    }

    fn send(&mut self, rest: &str, now: u64) {
        let body = format!("pid={}:time={now}:{rest}", self.pid);
        let mac = signed(&body, &self.theirs);
        self.out.extend_from_slice(format!("\x1b]7577;{body}:mac={mac}\x1b\\").as_bytes());
    }
}

/// Where a report starts, and whether all of its opening is there. A piece of one at the
/// very end may be the start of a report whose rest has not been read.
fn find_start(data: &[u8]) -> Option<(usize, bool)> {
    let mut from = 0;
    while let Some(at) = data[from..].iter().position(|&b| b == 0x1b) {
        let at = from + at;
        let tail = &data[at..];
        if tail.starts_with(START) {
            return Some((at, true));
        }
        if START.starts_with(tail) {
            return Some((at, false));
        }
        from = at + 1;
    }
    None
}

fn is_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_lowercase())
}

fn is_value(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b))
}

fn is_token(token: &str) -> bool {
    (22..=64).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Text a report can carry: no control characters.
fn is_text(text: &str) -> bool {
    !text.chars().any(|c| c.is_control())
}

/// A program as a report names it: a bare name, or the whole path to it.
fn is_program(word: &str) -> bool {
    !word.is_empty() && is_text(word) && if word.contains('/') { word.starts_with('/') } else { !word.starts_with('-') }
}

fn number(value: &str) -> Option<u64> {
    let digits = !value.starts_with('0') && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| value.parse().ok())?
}

/// The `mac` of a report: a hash of what it says and of the token after it.
fn signed(said: &str, token: &str) -> String {
    let hash = sha256(format!("{said}:{token}").as_bytes());
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A token for the program: 128 bits from the system, 22 characters.
fn fresh_token() -> Option<String> {
    let mut random = [0u8; 16];
    std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut random).ok()?;
    let token: String = base64(&random).chars().filter(|&c| c != '=').collect();
    Some(token.replace('+', "-").replace('/', "_"))
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = chunk.iter().fold(0u32, |group, &byte| group << 8 | byte as u32) << (8 * (3 - chunk.len()));
        for place in 0..4 {
            match place <= chunk.len() {
                true => out.push(BASE64[(group >> (18 - 6 * place) & 63) as usize] as char),
                false => out.push('='),
            }
        }
    }
    out
}

/// One `argv` element or a `cwd`, decoded. Padding may be left out, but not half of it.
fn text(element: &str) -> Option<String> {
    let digits = element.trim_end_matches('=');
    let padding = element.len() - digits.len();
    if digits.len() % 4 == 1 || padding > 0 && (padding > 2 || !element.len().is_multiple_of(4)) {
        return None;
    }
    let mut bytes = Vec::with_capacity(digits.len() / 4 * 3 + 2);
    for chunk in digits.as_bytes().chunks(4) {
        let mut group = 0u32;
        for &digit in chunk {
            group = group << 6 | BASE64.iter().position(|&b| b == digit)? as u32;
        }
        group <<= 6 * (4 - chunk.len());
        bytes.extend_from_slice(&group.to_be_bytes()[1..chunk.len()]);
    }
    String::from_utf8(bytes).ok().filter(|text| is_text(text))
}

/// SHA-256 (FIPS 180-4).
fn sha256(message: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut padded = message.to_vec();
    padded.push(0x80);
    padded.resize((padded.len() + 8).div_ceil(64) * 64 - 8, 0);
    padded.extend_from_slice(&(message.len() as u64 * 8).to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ w[i - 15] >> 3;
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ w[i - 2] >> 10;
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t1 = h.wrapping_add(s1).wrapping_add(e & f ^ !e & g).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add(a & b ^ a & c ^ b & c);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (sum, add) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *sum = sum.wrapping_add(add);
        }
    }
    let mut hash = [0u8; 32];
    for (bytes, word) in hash.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *bytes = word.to_be_bytes();
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEIRS: &str = "the-terminals-own-token";
    const OURS: &str = "dummy-token-replace-me";
    const NOW: u64 = 1795543200;
    const CHILD: u32 = 74877;
    const SELF: u32 = 4242;

    fn relay() -> Relay {
        let ahead = ["tmod", "-r"].map(str::to_string);
        let mut relay = Relay::new(THEIRS.to_string(), OURS.to_string(), &ahead, SELF).unwrap();
        relay.set_child(CHILD);
        relay
    }

    /// A report as a program holding `token` writes it.
    fn report(said: &str, token: &str) -> String {
        format!("\x1b]7577;{said}:mac={}\x1b\\", signed(said, token))
    }

    fn words(words: &[&str]) -> String {
        words.iter().map(|word| base64(word.as_bytes())).collect::<Vec<_>>().join(",")
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha256_is_sha256() {
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hex(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Lengths around where the padding spills into a block of its own.
        for (len, hash) in [
            (55, "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"),
            (56, "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"),
            (64, "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"),
        ] {
            assert_eq!(hex(&sha256(&vec![b'a'; len])), hash, "{len}");
        }
    }

    /// The examples in the protocol's own text, which are signed with `OURS`.
    #[test]
    fn reports_are_signed_as_the_protocol_says() {
        for (said, mac) in [
            ("pid=74877:time=1795543200:clear=1", "c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93"),
            (
                "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt",
                "9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b",
            ),
            (
                "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=",
                "35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1",
            ),
            (
                "pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94",
                "e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65",
            ),
        ] {
            assert_eq!(signed(said.trim_end_matches(":mac="), OURS), mac, "{said}");
        }
    }

    #[test]
    fn base64_goes_both_ways() {
        assert_eq!(words(&["nvim", "-S", "a"]), "bnZpbQ==,LVM=,YQ==");
        for word in ["", "a", "ab", "abc", "abcd", "한글 경로/파일"] {
            assert_eq!(text(&base64(word.as_bytes())).as_deref(), Some(word));
            assert_eq!(text(base64(word.as_bytes()).trim_end_matches('=')).as_deref(), Some(word), "without padding");
        }
        for broken in ["a", "ab=", "abc==", "a===", "ab==cd", "a b", "bnZp*Q==", "/w==", "Cg==", "wps="] {
            assert_eq!(text(broken), None, "{broken:?}");
        }
    }

    #[test]
    fn a_report_about_the_program_becomes_one_about_us() {
        let mut relay = relay();
        let theirs = report(&format!("pid={CHILD}:time={NOW}:argv={}", words(&["claude", "--resume", "abc"])), OURS);
        let sent = relay.pass_at(format!("before{theirs}after").as_bytes(), NOW + 2).to_vec();
        let said = format!("pid={SELF}:time={}:argv={}", NOW + 2, words(&["tmod", "-r", "claude", "--resume", "abc"]));
        assert_eq!(String::from_utf8(sent).unwrap(), format!("before{}after", report(&said, THEIRS)));
    }

    #[test]
    fn the_rest_of_a_report_goes_along() {
        let mut relay = relay();
        let cwd = base64(b"/home/user/src");
        let said = format!("cwd={cwd}:time={NOW}:later=x.y:need=cwd,argv:argv={}:pid={CHILD}", words(&["lazygit", ""]));
        let sent = relay.pass_at(report(&said, OURS).as_bytes(), NOW).to_vec();
        let ours = format!("pid={SELF}:time={NOW}:cwd={cwd}:need=cwd,argv:argv={}", words(&["tmod", "-r", "lazygit", ""]));
        assert_eq!(String::from_utf8(sent).unwrap(), report(&ours, THEIRS));

        let sent = relay.pass_at(report(&format!("pid={CHILD}:time={NOW}:clear=1"), OURS).as_bytes(), NOW).to_vec();
        assert_eq!(String::from_utf8(sent).unwrap(), report(&format!("pid={SELF}:time={NOW}:clear=1"), THEIRS));
    }

    #[test]
    fn a_report_comes_out_the_same_however_it_is_cut() {
        let theirs = report(&format!("pid={CHILD}:time={NOW}:argv={}", words(&["claude"])), OURS);
        for stream in [format!("a\x1b[1mb{theirs}c\x1b]0;title\x07d\x1b"), theirs.replace("\x1b\\", "\x07") + "\x1b]75"] {
            let whole = relay().pass_at(stream.as_bytes(), NOW).to_vec();
            assert!(whole.windows(7).filter(|w| *w == START).count() == 1 && !whole.ends_with(b"\x1b]75"));
            for cut in 1..stream.len() {
                let mut relay = relay();
                let mut sent = relay.pass_at(&stream.as_bytes()[..cut], NOW).to_vec();
                sent.extend_from_slice(relay.pass_at(&stream.as_bytes()[cut..], NOW));
                assert_eq!(sent, whole, "cut at {cut}");
            }
        }
    }

    #[test]
    fn output_without_a_report_is_not_touched() {
        let mut relay = relay();
        for stream in ["plain text", "\x1b[31mred\x1b[m \x1b]8;;http://a\x1b\\link\x1b]8;;\x1b\\", "\x1b]7501;state=idle\x1b\\"] {
            let sent = relay.pass_at(stream.as_bytes(), NOW);
            assert!(std::ptr::eq(sent, stream.as_bytes()), "{stream:?}");
        }
        // The start of some other sequence at the end is kept until it is known not to be a report.
        assert_eq!(relay.pass_at(b"a\x1b]7", NOW), b"a");
        assert_eq!(relay.pass_at(b"501;state=idle\x07b", NOW), b"\x1b]7501;state=idle\x07b");
        // And handed over when nothing more comes, unless it had become a report.
        assert_eq!(relay.pass_at(b"c\x1b", NOW), b"c");
        assert_eq!(relay.rest(), b"\x1b");
        assert_eq!(relay.pass_at(b"\x1b]7577;pid=1", NOW), b"");
        assert_eq!(relay.rest(), b"");
    }

    #[test]
    fn a_report_that_is_called_off_or_never_ends_is_left_to_the_terminal() {
        let said = format!("pid={CHILD}:time={NOW}:argv={}", words(&["claude"]));
        let theirs = report(&said, OURS);
        let unfinished = theirs.trim_end_matches("\x1b\\");
        for stream in [format!("{unfinished}\x18x"), format!("{unfinished}\x1ax"), format!("{unfinished}\x1b[1mx")] {
            assert_eq!(relay().pass_at(stream.as_bytes(), NOW), stream.as_bytes());
        }
        // A report called off by the start of a real one.
        let sent = relay().pass_at(format!("{unfinished}{theirs}").as_bytes(), NOW).to_vec();
        assert!(sent.starts_with(unfinished.as_bytes()) && sent.ends_with(report(&format!("pid={SELF}:time={NOW}:argv={}", words(&["tmod", "-r", "claude"])), THEIRS).as_bytes()));

        let mut relay = relay();
        let long = format!("\x1b]7577;{}", "a".repeat(LONGEST));
        assert_eq!(relay.pass_at(b"\x1b]7577;", NOW), b"");
        assert_eq!(relay.pass_at(&long.as_bytes()[7..], NOW), long.as_bytes());
        assert_eq!(relay.pass_at(b"aaa\x07", NOW), b"aaa\x07");
    }

    #[test]
    fn a_report_we_cannot_vouch_for_changes_nothing() {
        let argv = words(&["claude"]);
        let good = format!("pid={CHILD}:time={NOW}:argv={argv}");
        let ignored = [
            report(&good, THEIRS),
            report(&good, "some-other-token-entirely"),
            format!("\x1b]7577;{good}\x1b\\"),
            format!("\x1b]7577;mac={}:{good}\x1b\\", signed(&good, OURS)),
            format!("\x1b]7577;{good}:mac={}\x1b\\", signed(&good, OURS).to_uppercase()),
            "\x1b]7577;?\x1b\\".to_string(),
            "\x1b]7577;\x1b\\".to_string(),
            report(&format!("pid={CHILD}:time={}:argv={argv}", NOW - 61), OURS),
            report(&format!("pid={CHILD}:time={}:argv={argv}", NOW + 61), OURS),
            report(&format!("pid={CHILD}:time=99999999999999999999999:argv={argv}"), OURS),
            report(&format!("pid={CHILD}:argv={argv}"), OURS),
            // About a process the program started, which our command line does not bring back.
            report(&format!("pid={}:time={NOW}:argv={argv}", CHILD + 1), OURS),
            report(&format!("pid={SELF}:time={NOW}:argv={argv}"), OURS),
        ];
        for theirs in &ignored {
            let mut relay = relay();
            assert!(!relay.pass_at(report(&good, OURS).as_bytes(), NOW).is_empty());
            assert_eq!(relay.pass_at(format!("a{theirs}b").as_bytes(), NOW), b"ab", "{theirs:?}");
            assert!(relay.reported);
        }
        // An older report does not take the place of a newer one.
        let mut relay = relay();
        relay.pass_at(report(&good, OURS).as_bytes(), NOW);
        assert_eq!(relay.pass_at(report(&format!("pid={CHILD}:time={}:argv={argv}", NOW - 1), OURS).as_bytes(), NOW), b"");
        assert!(!relay.pass_at(report(&good, OURS).as_bytes(), NOW).is_empty());
    }

    #[test]
    fn a_report_that_breaks_a_rule_takes_our_record_with_it() {
        let argv = words(&["claude"]);
        let rejected = [
            format!("pid={CHILD}:time={NOW}:argv={}", words(&["./run.sh"])),
            format!("pid={CHILD}:time={NOW}:argv={}", words(&["-rf"])),
            format!("pid={CHILD}:time={NOW}:argv={}", words(&["bin/claude"])),
            format!("pid={CHILD}:time={NOW}:argv="),
            format!("pid={CHILD}:time={NOW}:argv={argv},a"),
            format!("pid={CHILD}:time={NOW}:argv={argv},{}", base64(b"two\nlines")),
            format!("pid={CHILD}:time={NOW}:argv={argv}:clear=1"),
            format!("pid={CHILD}:time={NOW}"),
            format!("pid={CHILD}:time={NOW}:clear=2"),
            format!("pid={CHILD}:time={NOW}:argv={argv}:cwd={}", base64(b"project")),
            format!("pid={CHILD}:time={NOW}:argv={argv}:need=later"),
            format!("pid={CHILD}:time={NOW}:argv={argv}:argv={argv}"),
            format!("pid={CHILD}:time={NOW}:argv={argv}:pid={CHILD}"),
            format!("pid={CHILD}:time={NOW}:argv={argv}:Key=1"),
            format!("pid={CHILD}:time={NOW}:argv={argv}:key"),
            format!("pid={CHILD}:time={NOW}:argv={argv}:key=a b"),
            format!("pid={CHILD}:time={NOW}:argv={argv}:"),
        ];
        let cleared = report(&format!("pid={SELF}:time={NOW}:clear=1"), THEIRS);
        for said in &rejected {
            // With nothing reported there is nothing to take back.
            assert_eq!(relay().pass_at(report(said, OURS).as_bytes(), NOW), b"", "{said}");

            let mut relay = relay();
            relay.pass_at(report(&format!("pid={CHILD}:time={NOW}:argv={argv}"), OURS).as_bytes(), NOW);
            let sent = relay.pass_at(report(said, OURS).as_bytes(), NOW).to_vec();
            assert_eq!(String::from_utf8(sent).unwrap(), cleared, "{said}");
            assert_eq!(relay.pass_at(report(said, OURS).as_bytes(), NOW), b"", "only once: {said}");
        }
    }

    #[test]
    fn neither_token_is_ever_sent() {
        let mut relay = relay();
        let stream = format!("{}x", report(&format!("pid={CHILD}:time={NOW}:argv={}", words(&["claude"])), OURS));
        let sent = String::from_utf8(relay.pass_at(stream.as_bytes(), NOW).to_vec()).unwrap();
        assert!(!sent.contains(THEIRS) && !sent.contains(OURS));
    }

    #[test]
    fn only_a_command_line_that_can_be_reported_is() {
        let relay = |theirs: &str, ahead: &[&str]| {
            let ahead: Vec<String> = ahead.iter().map(|word| word.to_string()).collect();
            Relay::new(theirs.to_string(), OURS.to_string(), &ahead, SELF).is_some()
        };
        assert!(relay(THEIRS, &["tmod"]));
        assert!(relay(THEIRS, &["/usr/local/bin/tmod", "-c", "80", "--"]));
        assert!(!relay(THEIRS, &[]));
        assert!(!relay(THEIRS, &["./tmod"]));
        assert!(!relay(THEIRS, &["-tmod"]));
        assert!(!relay(THEIRS, &["tmod", "-c", "8\n0"]));
        assert!(!relay("short", &["tmod"]));
        assert!(!relay("has a space in it, and is long enough", &["tmod"]));
    }

    #[test]
    fn a_fresh_token_is_one_a_terminal_may_give() {
        let (one, other) = (fresh_token().unwrap(), fresh_token().unwrap());
        assert!(is_token(&one) && one.len() == 22 && one != other, "{one} {other}");
    }
}
