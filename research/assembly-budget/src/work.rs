pub fn checksum(input: &[u8]) -> u32 {
    input.iter().fold(2_166_136_261u32, |n, &b| {
        (n ^ u32::from(b)).wrapping_mul(16_777_619)
    })
}
