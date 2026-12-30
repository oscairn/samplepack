// SPDX-License-Identifier: AGPL-3.0-or-later
//! The read positions of a pool of voices, as structure of arrays: 32.32 fixed point source frames, the step of an output
//! frame, and the step's own ramp over a control step.
use crate::interp::Interpolator;
#[cfg(not(feature = "std"))]
use crate::math::Real as _;
use crate::reader::{Reader, Window};
use crate::simd::{Vf, Vp, W};
use crate::stream::Streams;
use crate::{MAX_STEP, PIECE};

/// `N` voices, a multiple of [`W`].
#[repr(C, align(64))]
pub struct Heads<const N: usize> {
    pos: [i64; N],
    step: [i64; N],
    ramp: [i64; N],
    kernel: [i32; N],
}

impl<const N: usize> Default for Heads<N> {
    fn default() -> Self {
        const { assert!(N.is_multiple_of(W)) };
        Self {
            pos: [0; N],
            step: [0; N],
            ramp: [0; N],
            kernel: [0; N],
        }
    }
}

/// A lane's windows, one a voice.
pub type Bases = [*const f32; W];

static SILENCE: [f32; 32] = [0.0; 32];

impl<const N: usize> Heads<N> {
    /// Voice `i` at its source's first frame, standing still.
    pub fn start(&mut self, i: usize) {
        self.pos[i] = 0;
        self.halt(i);
    }
    /// Voice `i` stays where it is.
    pub fn halt(&mut self, i: usize) {
        self.step[i] = 0;
        self.ramp[i] = 0;
    }
    pub fn position(&self, i: usize) -> i64 {
        self.pos[i]
    }
    /// The step no longer changes.
    #[inline(always)]
    pub fn hold(&mut self, i: usize) {
        self.ramp[i] = 0;
    }
    #[inline(always)]
    pub fn steady(&self, i: usize) -> bool {
        self.ramp[i] == 0
    }
    /// A new step (source frames per output frame), at once or in a straight line over the next [`PIECE`] frames, and the
    /// kernel it plays through ([`crate::interp::kernel_for`]).
    ///
    /// Non-finite or out-of-range steps are clamped to `[0.0, MAX_STEP]` (with `NaN` treated as `0.0`), and `kernel` is
    /// clamped to the valid bank range so audio-thread callers can never trigger panics or out-of-bounds reads.
    pub fn set_step(&mut self, i: usize, step: f64, kernel: i32, at_once: bool) {
        let step = if step.is_nan() { 0.0 } else { step.clamp(0.0, MAX_STEP) };
        let to = (step * 4_294_967_296.0).round() as i64;
        let max_kernel = ((crate::interp::KERNEL_BANK - 1) * crate::interp::KERNEL_FLOATS) as i32;
        self.kernel[i] = kernel.clamp(0, max_kernel);
        if at_once {
            self.step[i] = to;
            self.ramp[i] = 0;
        } else {
            self.ramp[i] = (to - self.step[i]) / PIECE as i64;
        }
    }
    /// Voice `to` becomes voice `from`.
    pub fn copy(&mut self, to: usize, from: usize) {
        self.pos[to] = self.pos[from];
        self.step[to] = self.step[from];
        self.ramp[to] = self.ramp[from];
        self.kernel[to] = self.kernel[from];
    }

    /// Voice `i`'s window for the next `n` frames.
    #[inline(always)]
    pub fn feed<I: Interpolator, const C: usize>(
        &mut self,
        i: usize,
        reader: &mut Reader,
        streams: &mut Streams,
        n: usize,
        window: &mut Window,
    ) -> *const f32 {
        let taps = (I::BEHIND, I::AHEAD);
        reader.feed::<C>(streams, &mut self.pos[i], self.step[i], self.ramp[i], n, taps, window)
    }

    /// Voice `i` is one of a lane but does not play: a window of zeros, standing still.
    #[inline(always)]
    pub fn idle<const C: usize>(&mut self, i: usize) -> *const f32 {
        self.start(i);
        SILENCE.as_ptr().wrapping_add(8 * C)
    }

    /// Plays the lane of voices from `o` on for `n` frames into `out`, each frame times `gain`'s next value; the
    /// positions move on.
    ///
    /// # Safety
    /// `bases` came from [`feed`](Self::feed) (with the same `I`, `C` and `n`) or [`idle`](Self::idle) just now, their
    /// windows are alive, and `o + W <= N`, `n <= PIECE`.
    #[inline(always)]
    pub unsafe fn fetch<I: Interpolator, const C: usize>(
        &mut self,
        o: usize,
        n: usize,
        bases: &Bases,
        mut gain: impl FnMut() -> Vf,
        out: &mut [[Vf; PIECE]; C],
    ) {
        debug_assert!(o + W <= N && n <= PIECE);
        // SAFETY: the lane lies in the arrays; the windows cover the taps of the n frames
        unsafe {
            let kernel = &*self.kernel.as_ptr().add(o).cast::<[i32; W]>();
            let mut pos = Vp::load(self.pos.as_ptr().add(o));
            let mut step = Vp::load(self.step.as_ptr().add(o));
            let mut frame = |s: usize, pos: Vp| {
                let v = I::at::<C>(bases, pos, kernel);
                let g = gain();
                for c in 0..C {
                    *out[c].get_unchecked_mut(s) = v[c] * g;
                }
            };
            if (o..o + W).any(|i| *self.ramp.get_unchecked(i) != 0) {
                let ramp = Vp::load(self.ramp.as_ptr().add(o));
                for s in 0..n {
                    frame(s, pos);
                    step = step + ramp;
                    pos = pos + step;
                }
                step.store(self.step.as_mut_ptr().add(o));
            } else {
                for s in 0..n {
                    frame(s, pos);
                    pos = pos + step;
                }
            }
            pos.store(self.pos.as_mut_ptr().add(o));
        }
    }
}
