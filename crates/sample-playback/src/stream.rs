// SPDX-License-Identifier: AGPL-3.0-or-later
//! Streamed audio: a fixed pool of rings of decoded frames, one a streaming voice, between the audio thread
//! ([`Streams`]) and the caller's I/O thread ([`StreamsIo`]). The two hand a ring over with atomics only, and the audio
//! thread never waits, locks or reads a frame not handed over:
//!
//! - `state`: free -> active by the audio thread when a voice starts (source and channels set before); active ->
//!   released when the voice ends; released -> free by the I/O thread, which then no longer touches the ring.
//! - `written`: stream frames handed over (stream frame 0 is the region's frame `head`), stored after their samples;
//!   frame f sits at ring frame f % [`RING_FRAMES`].
//! - `consumed`: stream frames the voice will not read again; the I/O thread writes frame f only while
//!   f < consumed + [`RING_FRAMES`].
//! - `speed`: source frames per output frame now, for the I/O thread's order of urgency.
//!
//! The audio thread records each change of state or `consumed`, and the caller wakes its I/O thread at most once a block
//! ([`Streams::take_wake`]), so that thread may sleep while it has nothing to do.
//!
//! An offline render sets [`OfflineSwitch`]; then a reader that finds fewer than two margins of frames handed over calls
//! the caller's wait function until they are, or nothing more comes, instead of giving its voice up.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::any::Any;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU8, Ordering::*};

use crate::view::OVERREAD;

/// Voices streaming at once.
pub const STREAMS: usize = 128;
/// A ring: four 1,024-frame blocks.
pub const RING_FRAMES: usize = 4096;
/// A streaming voice is late once fewer than this many frames past its reads are handed over and more are due: enough
/// to play a 16-frame fade at the largest step.
pub const MARGIN: i64 = 1152;

/// The caller's description of a region's streamed frames, for its I/O thread; this crate never looks inside.
pub type Source = Arc<dyn Any + Send + Sync>;

const FREE: u8 = 0;
const ACTIVE: u8 = 1;
const RELEASED: u8 = 2;

/// One ring, as both sides (and an offline render's wait function) see it.
pub struct Stream {
    state: AtomicU8,
    done: AtomicBool,
    channels: AtomicU8,
    speed: AtomicU32,
    written: AtomicI64,
    consumed: AtomicI64,
    source: UnsafeCell<Option<Source>>,
    ring: UnsafeCell<[i16; RING_FRAMES * 2 + OVERREAD as usize]>,
}

// SAFETY: `source` is written by the audio side while the state is free and read by the I/O side after it saw active
// (release/acquire on `state`); ring frames are written by the I/O side before `written` covers them and read by the
// audio side after. `Streams` and `StreamsIo` are the only two sides, and neither can be cloned.
unsafe impl Sync for Stream {}

impl Stream {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(FREE),
            done: AtomicBool::new(false),
            channels: AtomicU8::new(0),
            speed: AtomicU32::new(0),
            written: AtomicI64::new(0),
            consumed: AtomicI64::new(0),
            source: UnsafeCell::new(None),
            ring: UnsafeCell::new([0; RING_FRAMES * 2 + OVERREAD as usize]),
        }
    }
    /// Stream frames handed over.
    #[inline]
    pub fn written(&self) -> i64 {
        self.written.load(Acquire)
    }
    /// Nothing more comes: the frames ran out, or could not be read.
    #[inline]
    pub fn done(&self) -> bool {
        self.done.load(Acquire)
    }
    pub(crate) fn frame(&self, f: i64, channels: usize) -> *const i16 {
        self.ring
            .get()
            .cast::<i16>()
            .cast_const()
            .wrapping_add((f as usize % RING_FRAMES) * channels)
    }
    pub(crate) fn read_on(&self, consumed: i64, speed: f32) {
        self.consumed.store(consumed, Release);
        self.speed.store(speed.to_bits(), Relaxed);
    }
}

struct Shared {
    streams: Box<[Stream]>,
    offline: AtomicBool,
}

/// Blocks (an offline render only) until the stream frame is handed over or the stream is done.
pub type Wait = Box<dyn Fn(&Stream, i64) + Send>;

/// The audio thread's side of the pool.
pub struct Streams {
    shared: Arc<Shared>,
    next: usize,
    wake: bool,
    wait: Option<Wait>,
}

/// A ring a voice holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamId(u16);

/// Sets the pool's render mode, from any thread.
#[derive(Clone)]
pub struct OfflineSwitch(Arc<Shared>);

impl OfflineSwitch {
    pub fn set(&self, offline: bool) {
        self.0.offline.store(offline, Relaxed);
    }
}

/// The two sides of a new pool with `count` rings (clamped to at least 1). `wait` serves offline renders.
pub fn streams_with_capacity(count: usize, wait: Option<Wait>) -> (Streams, StreamsIo) {
    let count = count.clamp(1, usize::from(u16::MAX));
    let shared = Arc::new(Shared {
        streams: (0..count).map(|_| Stream::new()).collect(),
        offline: AtomicBool::new(false),
    });
    let io = StreamsIo {
        shared: shared.clone(),
        known: alloc::vec![false; count],
    };
    (
        Streams {
            shared,
            next: 0,
            wake: false,
            wait,
        },
        io,
    )
}

/// The two sides of a new pool of [`STREAMS`] rings. `wait` serves offline renders.
pub fn streams(wait: Option<Wait>) -> (Streams, StreamsIo) {
    streams_with_capacity(STREAMS, wait)
}

/// Memory estimate in bytes for a pool of `count` rings.
pub const fn pool_bytes_for(count: usize) -> usize {
    count.saturating_mul(core::mem::size_of::<Stream>())
}

/// The default pool's bytes (a memory estimate).
pub const POOL_BYTES: usize = pool_bytes_for(STREAMS);

impl Streams {
    /// Creates a new pool with `count` rings (clamped to at least 1). `wait` serves offline renders.
    pub fn with_capacity(count: usize, wait: Option<Wait>) -> (Self, StreamsIo) {
        streams_with_capacity(count, wait)
    }
    /// Number of rings in this pool.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.shared.streams.len()
    }
    /// A free ring for a voice that starts, given its source; `None` when every ring is taken.
    pub fn take(&mut self, source: &Source, channels: u8) -> Option<StreamId> {
        let cap = self.shared.streams.len();
        let k = (0..cap)
            .map(|k| (self.next + k) % cap)
            .find(|&k| self.shared.streams[k].state.load(Acquire) == FREE)?;
        let s = &self.shared.streams[k];
        // SAFETY: a free ring's source belongs to the audio side; the I/O side emptied it before it freed the ring
        unsafe { *s.source.get() = Some(source.clone()) };
        s.channels.store(channels, Relaxed);
        s.speed.store(1f32.to_bits(), Relaxed);
        s.state.store(ACTIVE, Release);
        self.next = (k + 1) % cap;
        self.wake = true;
        Some(StreamId(k as u16))
    }
    /// The voice no longer reads its ring: the I/O thread may take it back.
    pub fn release(&mut self, id: StreamId) {
        if let Some(s) = self.shared.streams.get(usize::from(id.0)) {
            s.state.store(RELEASED, Release);
            self.wake = true;
        }
    }
    /// Whether a ring started, was released or was read on since the last call: the caller wakes its I/O thread.
    #[inline]
    pub fn take_wake(&mut self) -> bool {
        core::mem::take(&mut self.wake)
    }
    pub fn offline_switch(&self) -> OfflineSwitch {
        OfflineSwitch(self.shared.clone())
    }
    /// The ring, about to be read on, and in an offline render the wait function.
    pub(crate) fn reading(&mut self, id: StreamId) -> (&Stream, Option<&Wait>) {
        self.wake = true;
        let wait = self.wait.as_ref().filter(|_| self.shared.offline.load(Relaxed));
        (&self.shared.streams[usize::from(id.0)], wait)
    }
}

/// What the I/O thread finds in a ring.
pub enum IoState {
    /// Nothing plays it (a released ring came back just now, or it was free).
    Free,
    /// A voice started on it since the last look: frames from stream frame 0 are due.
    Started,
    Active,
}

/// The I/O thread's side of the pool.
pub struct StreamsIo {
    shared: Arc<Shared>,
    /// Rings whose start [`StreamsIo::poll`] has reported.
    known: Vec<bool>,
}

impl StreamsIo {
    /// Number of rings in this pool.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.shared.streams.len()
    }
    /// Ring `k`'s state now; a released ring is given back, its source dropped here.
    pub fn poll(&mut self, k: usize) -> IoState {
        let Some(s) = self.shared.streams.get(k) else {
            return IoState::Free;
        };
        match s.state.load(Acquire) {
            RELEASED => {
                // SAFETY: a released ring belongs to the I/O side until it is free
                unsafe { *s.source.get() = None };
                s.written.store(0, Relaxed);
                s.consumed.store(0, Relaxed);
                s.done.store(false, Relaxed);
                self.known[k] = false;
                s.state.store(FREE, Release);
                IoState::Free
            }
            ACTIVE if !self.known[k] => {
                self.known[k] = true;
                IoState::Started
            }
            ACTIVE => IoState::Active,
            _ => IoState::Free,
        }
    }
    /// The source of a ring [`poll`](Self::poll) reported started or active.
    pub fn source<T: Any>(&self, k: usize) -> Option<&T> {
        // SAFETY: `known` says this side saw the ring active, and only this side leaves that state (in `poll`, by `&mut`)
        let source = if self.known.get(k).copied().unwrap_or(false) {
            unsafe { (*self.shared.streams[k].source.get()).as_deref() }
        } else {
            None
        };
        source?.downcast_ref()
    }
    /// Frames ring `k` has room for now, and the output frames until it runs out.
    pub fn room(&self, k: usize) -> (usize, f32) {
        let Some(s) = self.shared.streams.get(k) else {
            return (0, 0.0);
        };
        let ahead = s.written.load(Relaxed) - s.consumed.load(Acquire);
        let speed = f32::from_bits(s.speed.load(Relaxed)).max(1e-3);
        ((RING_FRAMES as i64 - ahead).max(0) as usize, ahead as f32 / speed)
    }
    /// Hands over the next `n` frames, `value(frame, channel)` each. Frames past the ring's room are left out.
    pub fn write(&mut self, k: usize, n: usize, mut value: impl FnMut(usize, usize) -> i16) {
        if !self.known.get(k).copied().unwrap_or(false) {
            return;
        }
        let n = n.min(self.room(k).0);
        let Some(s) = self.shared.streams.get(k) else {
            return;
        };
        let c = usize::from(s.channels.load(Relaxed)).clamp(1, 2);
        let w = s.written.load(Relaxed);
        for f in 0..n {
            let at = s.frame(w + f as i64, c).cast_mut();
            for ch in 0..c {
                // SAFETY: inside the ring, and past what `written` covers: the audio side does not read it yet
                unsafe { *at.add(ch) = value(f, ch) };
            }
        }
        s.written.store(w + n as i64, Release);
    }
    /// Nothing more comes for ring `k` (after the last frames handed over).
    pub fn finish(&mut self, k: usize) {
        if let Some(s) = self.shared.streams.get(k) {
            s.done.store(true, Release);
        }
    }
}
