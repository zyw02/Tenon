//! Toy ranking kernel. Each candidate occupies two bytes, quality then latency.
//! All four backends compile this exact routine. No I/O or host permissions.
#[inline(always)]
pub fn select<const LATENCY_AWARE: bool>(input: u64) -> u32 {
    let (mut best, mut score) = (4, 0);
    for i in 0..4 {
        let item = (input >> (i * 16)) as u16;
        let quality = item as u8;
        let delay = (item >> 8) as u8;
        if (!LATENCY_AWARE || delay <= 64) && (best == 4 || quality > score) {
            best = i;
            score = quality;
        }
    }
    best // 4 means no eligible candidate
}
