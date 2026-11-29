//! Show what a terminal of the given size would display after receiving the
//! bytes on stdin, using the vt100 crate. For checking that ptyopt's output
//! draws the same screen as the program's own output:
//!
//!     cargo run --example render -- 50 200 < recorded-output

use std::io::Read;

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<u16>().expect("usage: render ROWS COLS"));
    let (rows, cols) = (args.next().unwrap_or(24), args.next().unwrap_or(80));
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    let mut parser = vt100::Parser::new(rows, cols, 0);
    parser.process(&input);
    let screen = parser.screen();
    println!("cursor {:?}", screen.cursor_position());
    for (n, line) in screen.rows(0, cols).enumerate() {
        println!("{n:3} |{}", line.trim_end());
    }
    // Colors and attributes too, as the escape sequences that would redraw them.
    println!("formatted {:?}", String::from_utf8_lossy(&screen.contents_formatted()));
}
