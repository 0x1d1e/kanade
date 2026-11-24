#![allow(unsafe_code)]

use std::ffi::c_int;
use std::sync::Once;

// glibc's mallopt settings: the size served by its own mapping, and how many pools threads share
const M_MMAP_THRESHOLD: c_int = -3;
const M_ARENA_MAX: c_int = -8;

const MMAP_THRESHOLD: c_int = 128 * 1024;

const POOLS: c_int = 2;

static LIMIT: Once = Once::new();

unsafe extern "C" {
    fn mallopt(param: c_int, value: c_int) -> c_int;

    fn malloc_trim(pad: usize) -> c_int;
}

/*
 * glibc raises its mmap threshold after the first big block is freed, so later decode buffers
 * would stay in a pool; pinning it keeps them on their own mappings. Two pools stop every decode
 * thread leaving freed memory behind in a pool of its own.
 */
pub fn limit() {
    LIMIT.call_once(|| {
        let mapped = unsafe { mallopt(M_MMAP_THRESHOLD, MMAP_THRESHOLD) };
        let pooled = unsafe { mallopt(M_ARENA_MAX, POOLS) };

        assert!(
            mapped == 1 && pooled == 1,
            "failed to set the allocator's limits"
        );
    });
}

/*
 * a pool only shrinks from its end, so the gaps decoding, d-bus and niri's
 * events leave in the middle stay with the process; trimming gives them back
 */
pub(crate) fn trim_heap() {
    unsafe { malloc_trim(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_is_idempotent() {
        limit();
        limit();
    }
}
