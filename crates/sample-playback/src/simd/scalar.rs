// SPDX-License-Identifier: AGPL-3.0-or-later
use core::array::from_fn;
use core::ops::{Add, Div, Mul, Sub};

use crate::interp::PHASE_BITS;
#[cfg(not(feature = "std"))]
use crate::math::Real as _;

#[derive(Clone, Copy)]
#[repr(C, align(16))]
pub struct Vf([f32; 4]);

macro_rules! op {
    ($trait:ident $f:ident $op:tt) => {
        impl $trait for Vf {
            type Output = Vf;
            #[inline(always)]
            fn $f(self, o: Vf) -> Vf {
                Vf(from_fn(|k| self.0[k] $op o.0[k]))
            }
        }
    };
}
op!(Add add +);
op!(Sub sub -);
op!(Mul mul *);
op!(Div div /);

impl Vf {
    #[inline(always)]
    pub fn splat(x: f32) -> Vf {
        Vf([x; 4])
    }
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load(p: *const f32) -> Vf {
        Vf(from_fn(|k| unsafe { *p.add(k) }))
    }
    /// # Safety
    /// `p` is writable for four values.
    #[inline(always)]
    pub unsafe fn store(self, p: *mut f32) {
        for (k, x) in self.0.into_iter().enumerate() {
            unsafe { *p.add(k) = x };
        }
    }
    /// Four 16-bit samples as floats.
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load_i16(p: *const i16) -> Vf {
        Vf(from_fn(|k| f32::from(unsafe { *p.add(k) })))
    }
    /// Four interleaved stereo frames, split.
    /// # Safety
    /// `p` is readable for eight values.
    #[inline(always)]
    pub unsafe fn load_stereo(p: *const f32) -> (Vf, Vf) {
        unsafe { (Vf(from_fn(|k| *p.add(2 * k))), Vf(from_fn(|k| *p.add(2 * k + 1)))) }
    }
    /// self * b + c, rounded twice.
    #[inline(always)]
    pub fn mul_add(self, b: Vf, c: Vf) -> Vf {
        self * b + c
    }
    #[inline(always)]
    pub fn min(self, o: Vf) -> Vf {
        Vf(from_fn(|k| if self.0[k] < o.0[k] { self.0[k] } else { o.0[k] }))
    }
    #[inline(always)]
    pub fn max(self, o: Vf) -> Vf {
        Vf(from_fn(|k| if self.0[k] > o.0[k] { self.0[k] } else { o.0[k] }))
    }
    #[inline(always)]
    pub fn floor(self) -> Vf {
        Vf(self.0.map(|x| x.floor()))
    }
    /// self * 2^n for whole n.
    #[inline(always)]
    pub fn ldexp(self, n: Vf) -> Vf {
        Vf(from_fn(|k| {
            f32::from_bits(self.0[k].to_bits().wrapping_add(((n.0[k] as i32) << 23) as u32))
        }))
    }
    /// Whether any lane is above `x`.
    #[inline(always)]
    pub fn any_above(self, x: f32) -> bool {
        self.0.iter().any(|&v| v > x)
    }
    #[inline(always)]
    pub fn sum(self) -> f32 {
        (self.0[0] + self.0[1]) + (self.0[2] + self.0[3])
    }
    /// Lane k of the result: the sum of the k-th argument's lanes.
    #[inline(always)]
    pub fn sums(v: [Vf; 4]) -> Vf {
        Vf(from_fn(|k| v[k].sum()))
    }
    #[inline(always)]
    pub fn transpose(v: [Vf; 4]) -> [Vf; 4] {
        from_fn(|r| Vf(from_fn(|c| v[c].0[r])))
    }
}

/// Four read positions, 32 integer and 32 fraction bits.
#[derive(Clone, Copy)]
pub struct Vp([i64; 4]);

impl Add for Vp {
    type Output = Vp;
    #[inline(always)]
    fn add(self, o: Vp) -> Vp {
        Vp(from_fn(|k| self.0[k].wrapping_add(o.0[k])))
    }
}

const FRACTION: f32 = 1.0 / 16_777_216.0;

impl Vp {
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load(p: *const i64) -> Vp {
        Vp(from_fn(|k| unsafe { *p.add(k) }))
    }
    /// # Safety
    /// `p` is writable for four values.
    #[inline(always)]
    pub unsafe fn store(self, p: *mut i64) {
        for (k, x) in self.0.into_iter().enumerate() {
            unsafe { *p.add(k) = x };
        }
    }
    /// The whole frames.
    #[inline(always)]
    pub fn frames(self) -> [i32; 4] {
        self.0.map(|x| (x >> 32) as i32)
    }
    /// The fraction in [0, 1), its top 24 bits.
    #[inline(always)]
    pub fn fraction(self) -> Vf {
        Vf(self.0.map(|x| ((x as u32) >> 8) as f32 * FRACTION))
    }
    /// A kernel row's offset (the fraction's top `PHASE_BITS` bits times `stride`) and the fraction's next 24 bits in [0, 1).
    #[inline(always)]
    pub fn row(self, stride: u32) -> ([i32; 4], Vf) {
        let lo = self.0.map(|x| x as u32);
        (
            lo.map(|x| ((x >> (32 - PHASE_BITS)) * stride) as i32),
            Vf(lo.map(|x| ((x >> (8 - PHASE_BITS)) & 0xff_ffff) as f32 * FRACTION)),
        )
    }
}
