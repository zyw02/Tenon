//! Fixed Rust worker over two anonymous binary pipes.
#[path = "../../src/work.rs"]
mod work;
use std::io::{Read, Write};
fn main() -> std::io::Result<()> {
    let (mut reader, mut writer) = (std::io::stdin().lock(), std::io::stdout().lock());
    let mut input = vec![0u8; 270_336];
    let mut len = [0u8; 4];
    while reader.read_exact(&mut len).is_ok() {
        let data = &mut input[..u32::from_le_bytes(len) as usize];
        reader.read_exact(data)?;
        writer.write_all(&work::run(data, work::observed).to_le_bytes())?;
        writer.flush()?;
    }
    Ok(())
}
