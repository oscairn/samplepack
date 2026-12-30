// SPDX-License-Identifier: AGPL-3.0-or-later
//! One voice's way through its region. Positions are virtual (never wrapped into the loop); a piece's frames are copied
//! once into a float window (each frame serves every output frame whose taps reach it). One span of the region's audio
//! is cached and serves most pieces; the rest are gathered span by span.
use core::ptr;

use crate::simd::Vf;
use crate::stream::{StreamId, Streams, MARGIN, RING_FRAMES};
use crate::view::{SampleView, GUARD_POST, GUARD_PRE, OVERREAD};
use crate::{MAX_STEP, PIECE};

/// The frames of the largest piece's taps.
const WINDOW_FRAMES: usize = PIECE * (MAX_STEP as usize + 1) + 64;

/// A voice's frames for one piece, as floats.
#[repr(C, align(16))]
pub struct Window([f32; WINDOW_FRAMES * 2 + OVERREAD as usize]);

impl Default for Window {
    fn default() -> Self {
        Self([0.0; WINDOW_FRAMES * 2 + OVERREAD as usize])
    }
}

static ZEROS: [i16; GUARD_POST as usize * 2 + OVERREAD as usize] = [0; GUARD_POST as usize * 2 + OVERREAD as usize];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Supply {
    Good,
    /// Its stream fell behind.
    Late,
    /// And the voice was told to end.
    GivenUp,
}

pub struct Reader {
    view: *const SampleView,
    /// Frame x of [seg_lo, seg_hi) sits at `seg + x * channels`.
    seg: *const i16,
    seg_lo: i64,
    seg_hi: i64,
    /// Frames rebasing took off the positions.
    shift: i64,
    frames: u32,
    stream: Option<StreamId>,
    looped: bool,
    ended: bool,
    supply: Supply,
}

// SAFETY: the pointers lead into the view's buffers, which are immutable and shared by `Arc`, or a ring of the pool the
// reader is used with; the contract of `start` keeps the view alive wherever the reader goes.
unsafe impl Send for Reader {}

impl Default for Reader {
    /// A reader of nothing: every frame is zero.
    fn default() -> Self {
        Self {
            view: ptr::null(),
            seg: ptr::null(),
            seg_lo: 0,
            seg_hi: 0,
            shift: 0,
            frames: 0,
            stream: None,
            looped: false,
            ended: false,
            supply: Supply::Good,
        }
    }
}

impl Reader {
    /// From the region's first frame. `None` when it streams and every ring is taken.
    ///
    /// # Safety
    /// `view` stays alive and in place until the reader is dropped or replaced.
    pub unsafe fn start(view: &SampleView, streams: &mut Streams) -> Option<Self> {
        let stream = match &view.stream {
            Some(source) => Some(streams.take(source, view.channels)?),
            None => None,
        };
        let head = i64::from(view.head);
        // the cached span starts as the data in memory (`gather` finds the rest)
        let seg_hi = match view.looped {
            Some(l) => head.min(i64::from(l.start)),
            None if view.head == view.frames => head + i64::from(GUARD_POST),
            None => head,
        };
        Some(Self {
            view,
            seg: view.first(),
            seg_lo: -i64::from(GUARD_PRE),
            seg_hi,
            shift: 0,
            frames: view.frames,
            stream,
            looped: view.looped.is_some(),
            ended: false,
            supply: Supply::Good,
        })
    }

    /// The voice ends: its ring goes back.
    pub fn stop(&mut self, streams: &mut Streams) {
        if let Some(id) = self.stream.take() {
            streams.release(id);
        }
    }

    /// Past a one-shot's last frame.
    #[inline(always)]
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Its stream fell behind: the voice must end now, before it runs dry.
    #[inline(always)]
    pub fn late(&self) -> bool {
        self.supply == Supply::Late
    }

    /// The voice was told to end: `late` no longer says so.
    pub fn give_up(&mut self) {
        self.supply = Supply::GivenUp;
    }

    /// The frame at a position, if the cached span holds it (both sides of a mono one).
    pub fn peek(&self, pos: i64) -> Option<[f32; 2]> {
        let x = pos >> 32;
        if self.view.is_null() || !(self.seg_lo..self.seg_hi).contains(&x) {
            return None;
        }
        // SAFETY: the view is alive (`start`), and the cached span holds frame x
        unsafe {
            let c = usize::from((*self.view).channels);
            let p = self.seg.wrapping_offset(x as isize * c as isize);
            Some([f32::from(*p), f32::from(*p.add(c - 1))])
        }
    }

    /// The window of the taps of `n` frames from position `pos` on (rebased here to stay within an `i32`), the step
    /// growing by `ramp` a frame: a base pointer b with channel c of virtual frame f at `b + f * C + c`, for frames from
    /// `behind` before the first position to `ahead` past the last.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn feed<const C: usize>(
        &mut self,
        streams: &mut Streams,
        pos: &mut i64,
        step: i64,
        ramp: i64,
        n: usize,
        (behind, ahead): (usize, usize),
        window: &mut Window,
    ) -> *const f32 {
        if self.looped && *pos >> 32 > 1 << 30 {
            self.rebase::<C>(pos);
        } else if !self.looped && *pos >> 32 >= i64::from(self.frames) {
            self.ended = true; // the reads stay in the zero guard
            let hold = i64::from(self.frames).saturating_add(64);
            if *pos >> 32 > 1 << 30 && hold < i64::from(i32::MAX) - 1024 {
                *pos = hold << 32;
            }
        }
        let n = n.min(PIECE) as i64;
        let last = if n <= 1 {
            *pos
        } else {
            let m = n - 1;
            (*pos)
                .saturating_add(m.saturating_mul(step))
                .saturating_add(ramp.saturating_mul(m * n / 2))
        };
        let lo_pos = (*pos).min(last);
        let hi_pos = (*pos).max(last);
        let lo = (lo_pos >> 32) - behind as i64;
        let hi = ((hi_pos >> 32) + ahead as i64).min(lo + WINDOW_FRAMES as i64 - 1);
        let count = (hi - lo + 1) as usize;
        if !self.looped && *pos >> 32 >= i64::from(self.frames) {
            self.ended = true; // the reads stay in the zero guard
        }
        let out = window.0.as_mut_ptr();
        if lo >= self.seg_lo && hi < self.seg_hi {
            // four at a time: up to three values past the span, which every buffer has (OVERREAD; a ring's span ends
            // MARGIN frames before what is handed over)
            let from = self.seg.wrapping_offset(lo as isize * C as isize);
            for k in (0..count * C).step_by(4) {
                // SAFETY: as above; the window has OVERREAD values past its frames
                unsafe { Vf::load_i16(from.add(k)).store(out.add(k)) };
            }
        } else {
            self.gather::<C>(streams, lo, hi, step, out);
        }
        out.cast_const().wrapping_offset(-(lo as isize) * C as isize)
    }

    /// Takes whole loops off a position (at least 64 frames into the loop still).
    #[cold]
    fn rebase<const C: usize>(&mut self, pos: &mut i64) {
        // SAFETY: `start`'s contract
        let looped = unsafe { (*self.view).looped };
        let Some(l) = looped else { return };
        let len = i64::from(l.end.saturating_sub(l.start));
        if len <= 0 {
            return;
        }
        let past = (*pos >> 32) - i64::from(l.start) - 64;
        if past < len {
            return;
        }
        let off = past / len * len;
        *pos -= off << 32;
        self.shift += off;
        self.seg_lo -= off;
        self.seg_hi -= off;
        self.seg = self.seg.wrapping_offset(off as isize * C as isize);
    }

    /// Frames [lo, hi] span by span; the span holding `hi` becomes the cached one.
    #[inline(never)]
    fn gather<const C: usize>(&mut self, streams: &mut Streams, lo: i64, hi: i64, step: i64, out: *mut f32) {
        let mut x = lo;
        while x <= hi {
            let (at, frames) = match self.span::<C>(streams, x, lo, step) {
                (at, frames) if frames >= 1 => (at, frames),
                // not handed over (the margin keeps a playing voice from getting here)
                _ => {
                    self.fall_behind();
                    (ZEROS.as_ptr(), i64::from(GUARD_POST))
                }
            };
            let frames = frames.min(hi - x + 1);
            let count = frames as usize * C;
            // SAFETY: `span` says so many frames follow `at`; the window holds [lo, hi]
            let (from, to) = unsafe {
                let to = out.add((x - lo) as usize * C);
                (
                    core::slice::from_raw_parts(at, count),
                    core::slice::from_raw_parts_mut(to, count),
                )
            };
            for (t, &f) in to.iter_mut().zip(from) {
                *t = f32::from(f);
            }
            x += frames;
        }
    }

    fn fall_behind(&mut self) {
        if self.supply == Supply::Good {
            self.supply = Supply::Late;
        }
    }

    /// Where virtual frame `x` is and how many frames follow it there (fewer than 1: not handed over yet), for a piece
    /// whose reads start at `lo`. Caches the span; a ring's only up to [`MARGIN`] frames before what is handed over, so a
    /// piece reading closer comes back here to look again.
    fn span<const C: usize>(&mut self, streams: &mut Streams, x: i64, lo: i64, step: i64) -> (*const i16, i64) {
        // SAFETY: `start`'s contract (a default reader has no view, and no pool plays it)
        let Some(view) = (unsafe { self.view.as_ref() }) else {
            return (ZEROS.as_ptr(), 0);
        };
        let head = i64::from(view.head);
        let kept = view.kept_loop().map(|l| (i64::from(l.start), i64::from(l.end)));
        let resident = match kept {
            Some((start, _)) => head.min(start),
            None if view.head == view.frames => head + i64::from(GUARD_POST),
            None => head,
        };
        let (at, k, cache) = match kept {
            // one pass of the loop's body, in memory
            Some((start, end)) if x >= start => {
                if lo >= start {
                    self.stop(streams); // no frame before the loop is read again
                }
                let r = start + (x - start) % (end - start);
                let first = match &view.body {
                    Some(b) => b.as_ptr().wrapping_offset(-(start as isize) * C as isize),
                    None => view.first(),
                };
                (first.wrapping_offset(r as isize * C as isize), end - r, end - r)
            }
            _ if x >= -i64::from(GUARD_PRE) && x < resident => (
                view.first().wrapping_offset(x as isize * C as isize),
                resident - x,
                resident - x,
            ),
            _ if x < -i64::from(GUARD_PRE) => {
                let k = (-i64::from(GUARD_PRE) - x).min(i64::from(GUARD_POST));
                (ZEROS.as_ptr(), k, 0)
            }
            _ => {
                let Some(id) = self.stream else {
                    return (ZEROS.as_ptr(), 0);
                };
                let base = head - self.shift; // virtual frame of stream frame 0
                let stream_end = match kept {
                    Some((start, _)) => start,
                    None if self.looped => i64::MAX,
                    None => i64::from(view.frames) + i64::from(GUARD_POST),
                };
                let (s, wait) = streams.reading(id);
                let mut end = (s.written() + base).min(stream_end);
                s.read_on((lo - base).max(0), step as f32 * (1.0 / 4_294_967_296.0));
                if let Some(wait) = wait.filter(|_| end < stream_end && end - lo < 2 * MARGIN) {
                    wait(s, lo - base + 2 * MARGIN);
                    end = (s.written() + base).min(stream_end);
                }
                let f = x - base;
                let k = (RING_FRAMES as i64 - f % RING_FRAMES as i64).min(end - x);
                let at = s.frame(f, C);
                if end < stream_end && end - lo < MARGIN {
                    self.fall_behind();
                }
                // comes back at a 1,024-frame boundary (to hand back what it read) or MARGIN before the end
                let cache = if end < stream_end { k.min(end - MARGIN - x) } else { k };
                (at, k, cache.min(1024 - f % 1024))
            }
        };
        self.seg = at.wrapping_offset(-(x as isize) * C as isize);
        self.seg_lo = x;
        self.seg_hi = x + cache.max(0);
        (at, k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::{Interpolator, Sinc};
    use crate::stream::streams;

    #[test]
    fn one_shot_clamps_position_before_i32_wraparound() {
        let pcm = alloc::vec![1000i16; 64];
        let view = SampleView::whole(&pcm, 1, 44_100.0).unwrap();
        let (mut pool, _io) = streams(None);
        // SAFETY: `view` stays alive until `reader` is dropped below.
        let mut reader = unsafe { Reader::start(&view, &mut pool) }.unwrap();
        let mut window = Window::default();
        // Position well past the one-shot end and past 2^30 (would overflow i64/i32 if unclamped).
        let mut pos = ((1i64 << 30) + 100) << 32;
        let step = (MAX_STEP * 4_294_967_296.0) as i64;
        let _base = reader.feed::<1>(
            &mut pool,
            &mut pos,
            step,
            0,
            PIECE,
            (Sinc::BEHIND, Sinc::AHEAD),
            &mut window,
        );
        assert!(reader.ended());
        assert!(
            (pos >> 32) < i64::from(i32::MAX) - 1024,
            "one-shot position must be clamped safely below i32::MAX, got {}",
            pos >> 32
        );
        // Even a wrapped/negative position below -GUARD_PRE must stay in zeros, never OOB.
        let mut neg_pos = -10_000i64 << 32;
        let _base = reader.feed::<1>(
            &mut pool,
            &mut neg_pos,
            step,
            0,
            PIECE,
            (Sinc::BEHIND, Sinc::AHEAD),
            &mut window,
        );
    }
}
