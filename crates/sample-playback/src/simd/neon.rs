// SPDX-License-Identifier: AGPL-3.0-or-later
use core::arch::aarch64::*;
use core::ops::{Add, Div, Mul, Sub};

use crate::interp::PHASE_BITS;

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Vf(float32x4_t);

// SAFETY (every block here): NEON is part of the aarch64 baseline; the functions that take pointers state their own needs.
macro_rules! op {
    ($trait:ident $f:ident $i:ident) => {
        impl $trait for Vf {
            type Output = Vf;
            #[inline(always)]
            fn $f(self, o: Vf) -> Vf {
                Vf(unsafe { $i(self.0, o.0) })
            }
        }
    };
}
op!(Add add vaddq_f32);
op!(Sub sub vsubq_f32);
op!(Mul mul vmulq_f32);
op!(Div div vdivq_f32);

impl Vf {
    #[inline(always)]
    pub fn splat(x: f32) -> Vf {
        Vf(unsafe { vdupq_n_f32(x) })
    }
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load(p: *const f32) -> Vf {
        Vf(unsafe { vld1q_f32(p) })
    }
    /// # Safety
    /// `p` is writable for four values.
    #[inline(always)]
    pub unsafe fn store(self, p: *mut f32) {
        unsafe { vst1q_f32(p, self.0) }
    }
    /// Four 16-bit samples as floats.
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load_i16(p: *const i16) -> Vf {
        Vf(unsafe { vcvtq_f32_s32(vmovl_s16(vld1_s16(p))) })
    }
    /// Four interleaved stereo frames, split.
    /// # Safety
    /// `p` is readable for eight values.
    #[inline(always)]
    pub unsafe fn load_stereo(p: *const f32) -> (Vf, Vf) {
        let t = unsafe { vld2q_f32(p) };
        (Vf(t.0), Vf(t.1))
    }
    /// self * b + c, rounded once.
    #[inline(always)]
    pub fn mul_add(self, b: Vf, c: Vf) -> Vf {
        Vf(unsafe { vfmaq_f32(c.0, self.0, b.0) })
    }
    #[inline(always)]
    pub fn min(self, o: Vf) -> Vf {
        Vf(unsafe { vminq_f32(self.0, o.0) })
    }
    #[inline(always)]
    pub fn max(self, o: Vf) -> Vf {
        Vf(unsafe { vmaxq_f32(self.0, o.0) })
    }
    #[inline(always)]
    pub fn floor(self) -> Vf {
        Vf(unsafe { vrndmq_f32(self.0) })
    }
    /// self * 2^n for whole n.
    #[inline(always)]
    pub fn ldexp(self, n: Vf) -> Vf {
        Vf(unsafe {
            vreinterpretq_f32_s32(vaddq_s32(
                vreinterpretq_s32_f32(self.0),
                vshlq_n_s32::<23>(vcvtq_s32_f32(n.0)),
            ))
        })
    }
    /// Whether any lane is above `x`.
    #[inline(always)]
    pub fn any_above(self, x: f32) -> bool {
        unsafe { vmaxvq_u32(vcltq_f32(vdupq_n_f32(x), self.0)) != 0 }
    }
    #[inline(always)]
    pub fn sum(self) -> f32 {
        unsafe { vaddvq_f32(self.0) }
    }
    /// Lane k of the result: the sum of the k-th argument's lanes.
    #[inline(always)]
    pub fn sums(v: [Vf; 4]) -> Vf {
        Vf(unsafe { vpaddq_f32(vpaddq_f32(v[0].0, v[1].0), vpaddq_f32(v[2].0, v[3].0)) })
    }
    #[inline(always)]
    pub fn transpose(v: [Vf; 4]) -> [Vf; 4] {
        unsafe {
            let (t0, t1) = (vtrn1q_f32(v[0].0, v[1].0), vtrn2q_f32(v[0].0, v[1].0));
            let (t2, t3) = (vtrn1q_f32(v[2].0, v[3].0), vtrn2q_f32(v[2].0, v[3].0));
            let d = |x| vreinterpretq_f64_f32(x);
            let s = |x| Vf(vreinterpretq_f32_f64(x));
            [
                s(vtrn1q_f64(d(t0), d(t2))),
                s(vtrn1q_f64(d(t1), d(t3))),
                s(vtrn2q_f64(d(t0), d(t2))),
                s(vtrn2q_f64(d(t1), d(t3))),
            ]
        }
    }
}

/// Four read positions, 32 integer and 32 fraction bits.
#[derive(Clone, Copy)]
pub struct Vp(int64x2_t, int64x2_t);

impl Add for Vp {
    type Output = Vp;
    #[inline(always)]
    fn add(self, o: Vp) -> Vp {
        unsafe { Vp(vaddq_s64(self.0, o.0), vaddq_s64(self.1, o.1)) }
    }
}

impl Vp {
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load(p: *const i64) -> Vp {
        unsafe { Vp(vld1q_s64(p), vld1q_s64(p.add(2))) }
    }
    /// # Safety
    /// `p` is writable for four values.
    #[inline(always)]
    pub unsafe fn store(self, p: *mut i64) {
        unsafe {
            vst1q_s64(p, self.0);
            vst1q_s64(p.add(2), self.1);
        }
    }
    /// The whole frames.
    #[inline(always)]
    pub fn frames(self) -> [i32; 4] {
        let mut o = [0; 4];
        unsafe {
            vst1q_s32(
                o.as_mut_ptr(),
                vcombine_s32(vshrn_n_s64::<32>(self.0), vshrn_n_s64::<32>(self.1)),
            )
        };
        o
    }
    #[inline(always)]
    fn low(self) -> uint32x4_t {
        unsafe {
            vcombine_u32(
                vmovn_u64(vreinterpretq_u64_s64(self.0)),
                vmovn_u64(vreinterpretq_u64_s64(self.1)),
            )
        }
    }
    /// The fraction in [0, 1), its top 24 bits.
    #[inline(always)]
    pub fn fraction(self) -> Vf {
        Vf(unsafe { vcvtq_n_f32_u32::<24>(vshrq_n_u32::<8>(self.low())) })
    }
    /// A kernel row's offset (the fraction's top `PHASE_BITS` bits times `stride`) and the fraction's next 24 bits in [0, 1).
    #[inline(always)]
    pub fn row(self, stride: u32) -> ([i32; 4], Vf) {
        let mut row = [0; 4];
        unsafe {
            let lo = self.low();
            let r = vmulq_n_u32(vshrq_n_u32::<{ 32 - PHASE_BITS as i32 }>(lo), stride);
            vst1q_s32(row.as_mut_ptr(), vreinterpretq_s32_u32(r));
            let u = vandq_u32(vshrq_n_u32::<{ 8 - PHASE_BITS as i32 }>(lo), vdupq_n_u32(0xff_ffff));
            (row, Vf(vcvtq_n_f32_u32::<24>(u)))
        }
    }
}
