use std::io::{Read, Write};
#[path = "../policy.rs"]
mod routing;
fn main() {
    let (mut input, mut output) = (std::io::stdin().lock(), std::io::stdout().lock());
    let mut word = [0; 8];
    while input.read_exact(&mut word).is_ok() {
        let result = routing::select::<{ cfg!(revised) }>(u64::from_le_bytes(word));
        output.write_all(&result.to_le_bytes()).unwrap();
        output.flush().unwrap();
    }
}
