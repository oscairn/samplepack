// SPDX-License-Identifier: AGPL-3.0-or-later
//! The interpolators. The sinc kernels are 8-tap Kaiser-windowed sincs, `PHASES + 1` rows of the taps each (a voice
//! interpolates linearly between a row and the next), one kernel per cutoff 1.0, 0.95, ..., 0.05 of the source's Nyquist
//! ([`kernel_cut`]). The bank is constant data ([`crate::bank`], written from [`kernel_tap`]), one copy for every
//! instance and process that maps the binary.
use core::array::from_fn;

use crate::bank::BANK;
#[cfg(not(feature = "std"))]
use crate::math::Real as _;
use crate::simd::{Vf, Vp, W};

pub const TAPS: usize = 8;
pub const PHASE_BITS: u32 = 6;
pub const PHASES: usize = 1 << PHASE_BITS;
pub const KAISER_BETA: f64 = 9.5;
pub const KERNEL_BANK: usize = 20;
/// A kernel's floats, padded to whole cache lines.
pub const KERNEL_FLOATS: usize = ((PHASES + 1) * TAPS).div_ceil(16) * 16;

/// Kernel `k`'s cutoff, as a share of the source's Nyquist frequency.
pub fn kernel_cut(k: usize) -> f64 {
    1.0 - 0.05 * k as f64
}

/// The bank offset of the kernel whose cutoff is nearest `cutoff`.
pub fn kernel_for(cutoff: f32) -> i32 {
    let k = ((1.0 - f64::from(cutoff)) / 0.05).round() as i32;
    k.clamp(0, KERNEL_BANK as i32 - 1) * KERNEL_FLOATS as i32
}

fn bessel_i0(x: f64) -> f64 {
    let (mut s, mut t) = (1.0, 1.0);
    for k in 1..40 {
        let r = x / f64::from(2 * k);
        t *= r * r;
        s += t;
    }
    s
}

/// The bank's formula: tap `tap` of kernel `kernel`'s row `phase`, each row scaled to sum to 1 (no gain ripple across
/// the phases; the 1.0 kernel's row 0 is the identity).
pub fn kernel_tap(kernel: usize, phase: usize, tap: usize) -> f64 {
    let cut = kernel_cut(kernel);
    let half = (TAPS / 2) as f64;
    let at = |j: usize| {
        let x = phase as f64 / PHASES as f64 + half - 1.0 - j as f64;
        let u = x / half;
        let w = if u.abs() >= 1.0 {
            0.0
        } else {
            bessel_i0(KAISER_BETA * (1.0 - u * u).sqrt()) / bessel_i0(KAISER_BETA)
        };
        let cx = cut * x;
        let pi_x = core::f64::consts::PI * cx;
        // exact zeros at whole numbers
        w * if cx == 0.0 {
            1.0
        } else if cx == cx.floor() {
            0.0
        } else {
            pi_x.sin() / pi_x
        }
    };
    at(tap) / (0..TAPS).map(at).sum::<f64>()
}

/// Reads four voices' sources between their frames.
pub trait Interpolator {
    /// Frames read before and after the position's own.
    const BEHIND: usize;
    const AHEAD: usize;

    /// The value at each voice's position, per channel. `base[j]` is voice j's window: channel c of virtual frame f sits
    /// at `f * C + c`. `kernel[j]` is its kernel's offset in the bank.
    ///
    /// # Safety
    /// Every `base[j]` is readable for the frames from `BEHIND` before to `AHEAD` after the position's, and every
    /// `kernel[j]` came from [`kernel_for`].
    unsafe fn at<const C: usize>(base: &[*const f32; W], pos: Vp, kernel: &[i32; W]) -> [Vf; C];
}

/// Four-point, third-order Hermite.
pub struct Hermite;

impl Interpolator for Hermite {
    const BEHIND: usize = 1;
    const AHEAD: usize = 2;

    #[inline(always)]
    unsafe fn at<const C: usize>(base: &[*const f32; W], pos: Vp, _: &[i32; W]) -> [Vf; C] {
        let ix = pos.frames();
        let f = pos.fraction();
        let mut r = [[Vf::zero(); 4]; C];
        for j in 0..W {
            let p = base[j].wrapping_offset((ix[j] as isize - 1) * C as isize);
            // SAFETY: the caller's windows
            unsafe {
                if C == 1 {
                    r[0][j] = Vf::load(p);
                } else {
                    (r[0][j], r[1][j]) = Vf::load_stereo(p);
                }
            }
        }
        r.map(|v| {
            let [xm1, x0, x1, x2] = Vf::transpose(v);
            let half = Vf::splat(0.5);
            let c1 = half * (x1 - xm1);
            let c2 = Vf::splat(2.0).mul_add(x1, Vf::splat(-2.5).mul_add(x0, xm1)) - half * x2;
            let c3 = half.mul_add(x2 - xm1, Vf::splat(1.5) * (x0 - x1));
            c3.mul_add(f, c2).mul_add(f, c1).mul_add(f, x0)
        })
    }
}

/// The 8-tap Kaiser-windowed sinc from the bank, 64 phases with linear interpolation between them.
pub struct Sinc;

impl Interpolator for Sinc {
    const BEHIND: usize = TAPS / 2 - 1;
    const AHEAD: usize = TAPS / 2;

    #[inline(always)]
    unsafe fn at<const C: usize>(base: &[*const f32; W], pos: Vp, kernel: &[i32; W]) -> [Vf; C] {
        let ix = pos.frames();
        let (row, u) = pos.row(TAPS as u32);
        let u = u.to_array();
        let mut acc = [[Vf::zero(); W]; C];
        for j in 0..W {
            let p = base[j].wrapping_offset((ix[j] as isize - Self::BEHIND as isize) * C as isize);
            let u = Vf::splat(u[j]);
            let mut a = [Vf::zero(); C];
            // SAFETY: row + kernel is a row below the last of a kernel in the bank; the caller's windows
            unsafe {
                let r = BANK.0.as_ptr().offset((row[j] + kernel[j]) as isize);
                for k in (0..TAPS).step_by(4) {
                    let c0 = Vf::load(r.add(k));
                    let c = u.mul_add(Vf::load(r.add(TAPS + k)) - c0, c0);
                    if C == 1 {
                        a[0] = Vf::load(p.add(k)).mul_add(c, a[0]);
                    } else {
                        let (l, r) = Vf::load_stereo(p.add(2 * k));
                        a[0] = l.mul_add(c, a[0]);
                        a[1] = r.mul_add(c, a[1]);
                    }
                }
            }
            for c in 0..C {
                acc[c][j] = a[c];
            }
        }
        from_fn(|c| Vf::sums(acc[c]))
    }
}
