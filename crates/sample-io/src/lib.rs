// SPDX-License-Identifier: AGPL-3.0-or-later
//! Samples for Oscairn's instruments, from sample packs (the format: samplepack's docs/format.md) to the voices.
//!
//! - [`pack`]: pack files, each opened once per process and read at offsets, never mapped; their records checked and
//!   decoded.
//! - [`loader`]: a sound's waveforms and samples resolved, and what each region keeps in memory and what it streams.
//! - [`streamer`]: the process's one I/O thread, which decodes ahead into the rings of the voices that stream.
//! - [`hooks`]: what tests look at and turn.
pub mod hooks;
pub mod loader;
pub mod pack;
pub mod streamer;

pub use loader::{Region, Samples};
pub use pack::{Found, Pack, Record};
pub use streamer::{default_ring_budget, stream_ring_cap, Streamer};

use std::sync::{Mutex, MutexGuard, PoisonError};

/// The lock, also when a thread panicked while it held it: every state behind one is whole between statements.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
