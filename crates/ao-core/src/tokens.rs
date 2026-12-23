//! Token estimation. The API-reported usage is always the source of truth for
//! billing; this estimate is only used to decide thresholds and to label
//! *estimated* savings. ~4 bytes per token is a deliberately simple heuristic.

pub fn estimate(text: &str) -> u64 {
    estimate_bytes(text.len())
}

pub fn estimate_bytes(len: usize) -> u64 {
    (len as u64).div_ceil(4)
}
