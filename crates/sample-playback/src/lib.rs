// SPDX-License-Identifier: AGPL-3.0-or-later
//! Sample playback for Oscairn's instruments, below any voice architecture: what a voice reads its source with.
//!
//! - [`view`]: a region's audio as the caller holds it ([`SampleView`]): in memory whole, or its head in memory and the
//!   rest streamed, with a forward loop.
//! - [`stream`]: the rings streamed audio comes through, between the audio thread and the caller's I/O thread, with
//!   atomics only.
//! - [`reader`]: one voice's way through its region ([`Reader`]): loops, spans and streams resolved into a plain window
//!   of float frames, so the loops per sample have no branches.
//! - [`interp`]: the interpolators over those windows, four voices a lane, and the kernel bank.
//! - [`heads`]: the read positions of a pool of voices as structure of arrays, and the loop that plays a lane.
//! - [`simd`], [`math`]: the vector types and, without `std`, the float functions.
//!
//! Nothing here allocates while playing. A block is played in pieces of at most [`PIECE`] frames.
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod bank;
pub mod heads;
pub mod interp;
pub mod math;
pub mod reader;
pub mod simd;
pub mod stream;
pub mod view;

pub use heads::Heads;
pub use interp::{Hermite, Interpolator, Sinc};
pub use reader::{Reader, Window};
pub use stream::{Streams, StreamsIo};
pub use view::SampleView;

/// The most frames played at once.
pub const PIECE: usize = 16;
/// The largest step, in source frames per output frame: what the guard frames and the windows allow.
pub const MAX_STEP: f64 = 32.0;
