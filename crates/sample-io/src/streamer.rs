// SPDX-License-Identifier: AGPL-3.0-or-later
//! The process's one I/O thread ("osc-sampler-io", normal scheduling, never real-time), shared by every instance: it
//! decodes ahead into each streaming voice's ring, most urgent first, and takes released rings back. The audio thread
//! never waits for it and never takes a lock it holds; a voice whose next frames come too late is given up by the engine
//! (docs/design.md, "Streaming").
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use oscairn_sample_playback::stream::{
    streams_with_capacity, IoState, Stream, Streams, StreamsIo, RING_FRAMES, STREAMS,
};
use oscairn_sample_playback::view::{Loop, GUARD_POST};

use crate::hooks::{IDLE, STALL, THROTTLE, WAKES};
use crate::lock;
use crate::pack::{Decoder, Record};

/// Minimum allowed non-zero cap when `OSCAIRN_MAX_STREAM_RINGS` is set.
pub const MIN_STREAM_RINGS: usize = 16;
/// Maximum allowed non-zero cap when `OSCAIRN_MAX_STREAM_RINGS` is set.
pub const MAX_STREAM_RINGS: usize = 4096;

fn apply_ring_cap(desired: usize, env_val: Option<&str>) -> usize {
    match env_val.and_then(|s| s.trim().parse::<usize>().ok()) {
        Some(0) => desired.max(1),
        Some(raw) => desired.min(raw.clamp(MIN_STREAM_RINGS, MAX_STREAM_RINGS)).max(1),
        None => desired.max(1),
    }
}

/// Caps `desired` stream rings by the optional `OSCAIRN_MAX_STREAM_RINGS` environment variable
/// if set by the Oscairn host or device configuration:
/// - `"0"` means uncapped (`desired.max(1)`).
/// - Any non-zero `usize` is clamped to `16..=4096` and caps `desired` downward (`desired.min(cap).max(1)`).
/// - Unset or unparseable leaves `desired` uncapped (`desired.max(1)`).
pub fn stream_ring_cap(desired: usize) -> usize {
    let val = std::env::var("OSCAIRN_MAX_STREAM_RINGS").ok();
    apply_ring_cap(desired, val.as_deref())
}

/// Default stream ring budget for the current platform (`embedded` on embedded Linux `arm`/`aarch64`,
/// `desktop` elsewhere), capped by [`stream_ring_cap`].
pub fn default_ring_budget(embedded: usize, desktop: usize) -> usize {
    let desired = if cfg!(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "arm")
    )) {
        embedded
    } else {
        desktop
    };
    stream_ring_cap(desired)
}

/// Zero frames of a one-shot's tail handed over at once.
const TAIL_UNIT: u32 = 1024;
/// The longest an offline render waits for one ring: a stalled thread must not hang it.
const LONGEST_WAIT: Duration = Duration::from_secs(2);

/// What a ring plays: a region's frames past its head. Region frame f is frame `start + f` of the record.
pub struct Frames {
    pub record: Record,
    pub start: u32,
    /// The region frame that is stream frame 0.
    pub head: u32,
    /// The region frame the stream ends before.
    pub stop: u32,
    /// A loop too long to keep in memory: the stream plays it, without end.
    pub looped: Option<Loop>,
    /// Zero frames follow the last (a one-shot's end).
    pub tail: bool,
}

/// How far a ring's stream got.
#[derive(Clone, Copy, Default)]
struct Feed {
    /// The next region frame.
    at: u32,
    /// Zero frames still due after the last.
    zeros: u32,
    done: bool,
}

struct Pool {
    id: u64,
    io: StreamsIo,
    feeds: Vec<Feed>,
}

/// One run of the thread, from the first instance to the last.
#[derive(Default)]
struct Run {
    pools: Mutex<Vec<Pool>>,
    next_id: AtomicU64,
    stop: AtomicBool,
    /// Raised before the thread's last look for work; whoever lowers it unparks the thread, once.
    sleeping: AtomicBool,
    thread: OnceLock<Thread>,
    /// Offline renders waiting for a ring.
    waiters: AtomicU32,
    done_lock: Mutex<()>,
    done: Condvar,
}

impl Run {
    /// Wakes the thread if it sleeps. Never waits, locks or allocates.
    fn wake(&self) {
        WAKES.fetch_add(1, Relaxed);
        fence(SeqCst); // the ring's change before the flag (see `work`)
        if self.sleeping.load(Relaxed) && self.sleeping.swap(false, Relaxed) {
            if let Some(t) = self.thread.get() {
                t.unpark();
            }
        }
    }

    /// Blocks an offline render's audio thread until stream frame `frame` is handed over or the stream is done.
    fn wait(&self, s: &Stream, frame: i64) {
        let until = Instant::now() + LONGEST_WAIT;
        self.waiters.fetch_add(1, SeqCst);
        fence(SeqCst);
        self.wake();
        let mut guard = lock(&self.done_lock);
        while s.written() < frame && !s.done() && !self.stop.load(Acquire) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            guard = self
                .done
                .wait_timeout(guard, left)
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
        drop(guard);
        self.waiters.fetch_sub(1, Relaxed);
    }

    /// Tells the waiters that a ring changed. The change is stored before their count is read, and a waiter counts itself
    /// before it reads the change (both fenced), so one of the two sees the other.
    fn notify(&self) {
        fence(SeqCst);
        if self.waiters.load(Relaxed) > 0 {
            drop(lock(&self.done_lock));
            self.done.notify_all();
        }
    }

    fn work(&self) {
        let _ = self.thread.set(thread::current());
        let mut decoder = Decoder::new();
        let mut armed = false; // `sleeping` was raised before this pass
        while !self.stop.load(Acquire) {
            if self.pass(&mut decoder) {
                if armed {
                    self.sleeping.store(false, Relaxed); // an unpark already made is one more pass
                    armed = false;
                }
                self.notify();
                let pause = THROTTLE.load(Relaxed);
                if pause > 0 {
                    thread::sleep(Duration::from_micros(pause.into()));
                }
                continue;
            }
            IDLE.fetch_add(1, Release);
            // Nothing to do: sleep until a ring starts, is released or is read from. The flag goes up before one more
            // pass, and the audio thread changes a ring before its waker reads the flag (both fenced): either that pass
            // sees the change, or the waker sees the flag.
            if armed {
                thread::park();
            } else {
                self.sleeping.store(true, Relaxed);
                fence(SeqCst);
            }
            armed = !armed;
        }
    }

    /// Takes released rings back, and decodes the next frames of the active one that runs out first. False when no ring
    /// had room.
    fn pass(&self, d: &mut Decoder) -> bool {
        let stalled = STALL.load(Relaxed);
        let mut pools = lock(&self.pools);
        let mut best: Option<(f32, usize, usize)> = None;
        for (p, pool) in pools.iter_mut().enumerate() {
            for k in 0..pool.io.capacity() {
                match pool.io.poll(k) {
                    IoState::Free => continue,
                    IoState::Started => pool.start(k),
                    IoState::Active => {}
                }
                if stalled || pool.feeds[k].done {
                    continue;
                }
                let (room, left) = pool.io.room(k);
                if pool.unit(k) <= room && best.is_none_or(|(least, ..)| left < least) {
                    best = Some((left, p, k));
                }
            }
        }
        if let Some((_, p, k)) = best {
            pools[p].feed(k, d);
        }
        best.is_some()
    }
}

impl Pool {
    fn start(&mut self, k: usize) {
        self.feeds[k] = match self.io.source::<Frames>(k) {
            Some(s) => Feed {
                at: s.head,
                zeros: if s.tail { GUARD_POST } else { 0 },
                done: false,
            },
            None => Feed {
                done: true,
                ..Feed::default()
            },
        };
        if self.feeds[k].done {
            self.io.finish(k); // not ours: nothing comes
        }
    }

    /// Marks every ring in this pool as finished so offline waiters wake immediately on removal.
    fn finish_all(&mut self) {
        for k in 0..self.io.capacity() {
            self.io.finish(k);
        }
    }

    /// Frames the next unit hands over: the rest of the block that holds the next frame, or a piece of the tail.
    fn unit(&self, k: usize) -> usize {
        let feed = self.feeds[k];
        let Some(s) = self.io.source::<Frames>(k) else { return 0 };
        let size = u64::from(s.record.info().block_size);
        let n = if feed.at < s.stop {
            let pos = u64::from(s.start) + u64::from(feed.at);
            (size - pos % size).min(u64::from(s.stop - feed.at))
        } else {
            u64::from(feed.zeros)
        };
        n.min(if feed.at < s.stop {
            RING_FRAMES as u64
        } else {
            u64::from(TAIL_UNIT)
        }) as usize
    }

    fn feed(&mut self, k: usize, d: &mut Decoder) {
        let n = self.unit(k);
        let feed = &mut self.feeds[k];
        let Some(s) = self.io.source::<Frames>(k) else { return };
        if feed.at < s.stop {
            let size = u64::from(s.record.info().block_size);
            let frame = u64::from(s.start) + u64::from(feed.at);
            let at = (frame % size) as usize;
            let got = match u32::try_from(frame / size) {
                Ok(block) => match s.record.decode_block(block, d) {
                    Ok(got) => got,
                    Err(_) => {
                        // it cannot be read: nothing more comes, and the voice is given up as late
                        feed.done = true;
                        self.io.finish(k);
                        return;
                    }
                },
                Err(_) => 0,
            };
            feed.at = feed.at.saturating_add(n as u32);
            match s.looped {
                Some(l) if l.start < l.end && feed.at >= l.end => feed.at = l.start,
                _ if feed.at >= s.stop => feed.done = !s.tail,
                _ => {}
            }
            self.io
                .write(k, n, |f, ch| if at + f < got { d.channels[ch][at + f] } else { 0 });
        } else {
            feed.zeros = feed.zeros.saturating_sub(n as u32);
            feed.done = feed.zeros == 0;
            self.io.write(k, n, |_, _| 0);
        }
        if self.feeds[k].done {
            self.io.finish(k); // after the frames: a waiter that sees it has all of them
        }
    }
}

/// The thread, while an instance needs it.
static RUNNING: Mutex<Option<(Arc<Run>, JoinHandle<()>)>> = Mutex::new(None);

pub(crate) fn wake_running() -> bool {
    let running = lock(&RUNNING);
    if let Some((run, _)) = &*running {
        run.wake();
    }
    running.is_some()
}

/// An instance's part in the I/O thread, which starts with the first and stops with the last. Dropping it (on the main
/// thread) ends it: the thread no longer touches the instance's rings then.
pub struct Streamer {
    run: Arc<Run>,
    id: u64,
}

impl Streamer {
    /// A pool of [`STREAMS`] rings for one engine, and the thread serving them. An error when the thread cannot start.
    pub fn new() -> std::io::Result<(Self, Streams)> {
        Self::with_capacity(STREAMS)
    }

    /// A pool of `count` rings (clamped to at least 1) for one engine, and the thread serving them.
    pub fn with_capacity(count: usize) -> std::io::Result<(Self, Streams)> {
        let mut running = lock(&RUNNING);
        let run = match &*running {
            Some((run, _)) => run.clone(),
            None => {
                let run = Arc::new(Run::default());
                let own = run.clone();
                let handle = thread::Builder::new()
                    .name("osc-sampler-io".into())
                    .spawn(move || own.work())?;
                let _ = run.thread.set(handle.thread().clone()); // set once: the run is new
                *running = Some((run.clone(), handle));
                run
            }
        };
        let waiter = run.clone();
        let (streams, io) = streams_with_capacity(count, Some(Box::new(move |s, frame| waiter.wait(s, frame))));
        let cap = io.capacity();
        let id = run.next_id.fetch_add(1, Relaxed);
        let mut pools = lock(&run.pools);
        pools.push(Pool {
            id,
            io,
            feeds: vec![Feed::default(); cap],
        });
        drop(pools);
        Ok((Self { run, id }, streams))
    }

    /// The audio thread's wake, once a block when a ring changed ([`Streams::take_wake`]). Never waits, locks or
    /// allocates.
    pub fn wake(&self) {
        self.run.wake();
    }
}

impl Drop for Streamer {
    fn drop(&mut self) {
        let mut running = lock(&RUNNING);
        let mut pools: MutexGuard<Vec<Pool>> = lock(&self.run.pools);
        let at = pools.iter().position(|p| p.id == self.id);
        let pool = at.map(|at| pools.remove(at));
        let last = pools.is_empty();
        drop(pools);
        if let Some(mut pool) = pool {
            pool.finish_all();
            drop(pool); // its sources, outside the thread's lock
            self.run.notify();
        }
        let stop = running.take_if(|(r, _)| last && Arc::ptr_eq(r, &self.run));
        drop(running); // release RUNNING before joining so concurrent callers never block on thread exit
        if let Some((run, handle)) = stop {
            run.stop.store(true, Release);
            run.notify();
            handle.thread().unpark();
            let _ = handle.join(); // it only panics when a check in it is wrong: nothing to do about it here
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_cap_parsing_and_clamping() {
        // Unset or unparseable leaves desired untouched (at least 1).
        assert_eq!(apply_ring_cap(256, None), 256);
        assert_eq!(apply_ring_cap(256, Some("")), 256);
        assert_eq!(apply_ring_cap(256, Some("not-a-number")), 256);

        // Zero means uncapped (no clamping, at least 1).
        assert_eq!(apply_ring_cap(1024, Some("0")), 1024);
        assert_eq!(apply_ring_cap(2048, Some("0")), 2048);
        assert_eq!(apply_ring_cap(8192, Some(" 0 ")), 8192);
        assert_eq!(apply_ring_cap(0, Some("0")), 1);

        // Caps desired downward when below desired.
        assert_eq!(apply_ring_cap(256, Some("64")), 64);
        assert_eq!(apply_ring_cap(256, Some(" 128 ")), 128);
        assert_eq!(apply_ring_cap(512, Some("256")), 256);

        // Does not raise desired above what was requested.
        assert_eq!(apply_ring_cap(64, Some("512")), 64);

        // Clamps non-zero env cap to 16..=4096.
        assert_eq!(apply_ring_cap(256, Some("4")), MIN_STREAM_RINGS);
        assert_eq!(apply_ring_cap(256, Some("8")), MIN_STREAM_RINGS);
        assert_eq!(apply_ring_cap(8192, Some("9999")), MAX_STREAM_RINGS);
        assert_eq!(apply_ring_cap(2048, Some("4096")), 2048);
        assert_eq!(apply_ring_cap(512, Some("9999")), 512);
        assert_eq!(apply_ring_cap(0, Some("64")), 1);
    }

    #[test]
    fn stream_ring_cap_reads_env_and_default_budget_applies_cap() {
        let prev = std::env::var_os("OSCAIRN_MAX_STREAM_RINGS");
        std::env::set_var("OSCAIRN_MAX_STREAM_RINGS", "48");
        assert_eq!(stream_ring_cap(256), 48);
        assert_eq!(stream_ring_cap(32), 32);
        assert_eq!(default_ring_budget(64, 256), 48);
        assert_eq!(default_ring_budget(24, 24), 24);
        std::env::set_var("OSCAIRN_MAX_STREAM_RINGS", "0");
        assert_eq!(stream_ring_cap(1024), 1024);
        assert_eq!(stream_ring_cap(2048), 2048);
        match prev {
            Some(v) => std::env::set_var("OSCAIRN_MAX_STREAM_RINGS", v),
            None => std::env::remove_var("OSCAIRN_MAX_STREAM_RINGS"),
        }
    }

    #[test]
    fn streamer_with_capacity_allocates_requested_rings() {
        let (_streamer, streams) = Streamer::with_capacity(64).unwrap();
        assert_eq!(streams.capacity(), 64);
    }
}
