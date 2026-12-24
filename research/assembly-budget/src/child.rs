mod work;
use std::io::{self, BufRead, Write};
fn main() {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    writeln!(output, "ready").unwrap();
    output.flush().unwrap();
    let mut line = String::new();
    while input.read_line(&mut line).unwrap() != 0 {
        let item = line.strip_suffix('\n').unwrap();
        writeln!(output, "{}", work::checksum(item.as_bytes())).unwrap();
        output.flush().unwrap();
        line.clear();
    }
}
