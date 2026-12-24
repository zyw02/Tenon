//! Identical algorithm in all hosts. Signed-off local input only.
#[inline(never)]
pub fn observed(value: u32) -> u32 {
    value.wrapping_mul(2654435761).rotate_left(5) ^ 7919
}

#[allow(dead_code)]
#[inline(never)]
pub fn run(frame: &[u8], read: impl Fn(u32) -> u32) -> u64 {
    let seed = u32::from_le_bytes(frame[1..5].try_into().unwrap());
    let data = &frame[5..];
    match frame[0] {
        0 => u64::from(observed(seed)),
        // Deliberately touch only the ends. Measures input transfer, not a full scan.
        1 => (data.len() as u64) ^ u64::from(data[0]) ^ u64::from(data[data.len() - 1]) << 32,
        2 => data.iter().fold(seed as u64, |s, &b| {
            s.wrapping_add(b as u64)
                .rotate_left(11)
                .wrapping_mul(0x9e3779b185ebca87)
        }),
        3 => {
            let rows: serde_json::Value = serde_json::from_slice(data).unwrap();
            rows.as_array()
                .unwrap()
                .iter()
                .filter_map(|row| {
                    if row["allow"].as_bool()? && row["latency"].as_u64()? <= 70 {
                        row["score"].as_u64()
                    } else {
                        None
                    }
                })
                .sum()
        }
        4 => (0..seed).map(|index| u64::from(read(index))).sum(),
        5 => data
            .chunks_exact(4)
            .map(|part| u64::from(u32::from_le_bytes(part.try_into().unwrap())))
            .sum(),
        _ => unreachable!("controlled benchmark"),
    }
}
