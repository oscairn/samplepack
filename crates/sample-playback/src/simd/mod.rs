// SPDX-License-Identifier: AGPL-3.0-or-later
//! The vector types the voice code is written against: four `f32` lanes ([`Vf`]) and four 32.32 fixed-point positions
//! ([`Vp`]), one voice a lane. NEON and SSE2 back ends, and a scalar one for every other target (or the `scalar`
//! feature). `mul_add` is fused on NEON only, so back ends agree within rounding, not to the bit.

#[cfg(all(target_arch = "aarch64", not(feature = "scalar")))]
mod neon;
#[cfg(all(target_arch = "aarch64", not(feature = "scalar")))]
pub use neon::*;

#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
mod sse2;
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
pub use sse2::*;

#[cfg(any(feature = "scalar", not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
mod scalar;
#[cfg(any(feature = "scalar", not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
pub use scalar::*;

/// Voices a lane holds.
pub const W: usize = 4;

impl core::ops::AddAssign for Vf {
    #[inline(always)]
    fn add_assign(&mut self, o: Vf) {
        *self = *self + o;
    }
}

impl Vf {
    pub const ZERO_LANES: [f32; W] = [0.0; W];

    #[inline(always)]
    pub fn zero() -> Vf {
        Vf::splat(0.0)
    }

    #[inline(always)]
    pub fn to_array(self) -> [f32; W] {
        let mut a = [0.0; W];
        // SAFETY: `a` holds four values.
        unsafe { self.store(a.as_mut_ptr()) };
        a
    }

    /// 2^x: a degree 5 Taylor series on the fraction, within 1.6e-4 relative (about 0.3 cent). Control rate only.
    #[inline(always)]
    #[allow(clippy::excessive_precision, clippy::approx_constant)] // the series' coefficients, as fitted
    pub fn exp2(self) -> Vf {
        let x = self.min(Vf::splat(30.0)).max(Vf::splat(-30.0));
        let n = x.floor();
        let f = x - n;
        let mut p = f.mul_add(Vf::splat(1.333_355_8e-3), Vf::splat(9.618_129_1e-3));
        for c in [5.550_410_9e-2, 2.402_265_0e-1, 6.931_471_8e-1, 1.0] {
            p = p.mul_add(f, Vf::splat(c));
        }
        p.ldexp(n)
    }

    /// sin(x) for |x| <= 1.6, within 1e-7. Control rate only.
    #[inline(always)]
    pub fn sin(self) -> Vf {
        let x2 = self * self;
        let mut p = x2.mul_add(Vf::splat(-1.0 / 39_916_800.0), Vf::splat(1.0 / 362_880.0));
        for c in [-1.0 / 5040.0, 1.0 / 120.0, -1.0 / 6.0] {
            p = p.mul_add(x2, Vf::splat(c));
        }
        (p * x2).mul_add(self, self)
    }
}
