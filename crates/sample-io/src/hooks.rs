// SPDX-License-Identifier: AGPL-3.0-or-later
//! Test hooks, for the whole process: the I/O thread stalled, slowed or waited for, reads made to fail, and counts.
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};

pub(crate) static STALL: AtomicBool = AtomicBool::new(false);
pub(crate) static FAIL_READS: AtomicBool = AtomicBool::new(false);
pub(crate) static THROTTLE: AtomicU32 = AtomicU32::new(0);
pub(crate) static IDLE: AtomicU64 = AtomicU64::new(0);
pub(crate) static WAKES: AtomicU64 = AtomicU64::new(0);
pub(crate) static BYTES_READ: AtomicU64 = AtomicU64::new(0);

/// While on, the I/O thread decodes nothing; released rings still come back.
pub fn stall(on: bool) {
    STALL.store(on, SeqCst);
    crate::streamer::wake_running();
}
/// The I/O thread pauses this many microseconds after each block it decodes: a reader too slow for real time.
pub fn throttle(microseconds: u32) {
    THROTTLE.store(microseconds, Relaxed);
}
/// While on, every read of a pack fails, as an I/O error would.
pub fn fail_reads(on: bool) {
    FAIL_READS.store(on, Relaxed);
}
/// Bytes read from packs so far.
pub fn bytes_read() -> u64 {
    BYTES_READ.load(Relaxed)
}
/// The I/O thread's passes that found nothing to do.
pub fn idle_passes() -> u64 {
    IDLE.load(Relaxed)
}
/// Times the I/O thread was asked to wake.
pub fn wakes() -> u64 {
    WAKES.load(Relaxed)
}
/// Waits until the I/O thread has filled every active ring. Returns at once when it does not run.
pub fn settle() {
    let from = IDLE.load(Acquire);
    while IDLE.load(Acquire) < from + 2 && crate::streamer::wake_running() {
        std::thread::sleep(std::time::Duration::from_micros(20));
    }
}
