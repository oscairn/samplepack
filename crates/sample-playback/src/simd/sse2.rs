// SPDX-License-Identifier: AGPL-3.0-or-later
use core::arch::x86_64::*;
use core::ops::{Add, Div, Mul, Sub};

use crate::interp::PHASE_BITS;

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Vf(__m128);

// SAFETY (every block here): SSE2 is part of the x86_64 baseline; the functions that take pointers state their own needs.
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
op!(Add add _mm_add_ps);
op!(Sub sub _mm_sub_ps);
op!(Mul mul _mm_mul_ps);
op!(Div div _mm_div_ps);

impl Vf {
    #[inline(always)]
    pub fn splat(x: f32) -> Vf {
        Vf(unsafe { _mm_set1_ps(x) })
    }
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load(p: *const f32) -> Vf {
        Vf(unsafe { _mm_loadu_ps(p) })
    }
    /// # Safety
    /// `p` is writable for four values.
    #[inline(always)]
    pub unsafe fn store(self, p: *mut f32) {
        unsafe { _mm_storeu_ps(p, self.0) }
    }
    /// Four 16-bit samples as floats.
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load_i16(p: *const i16) -> Vf {
        unsafe {
            let x = _mm_loadl_epi64(p.cast());
            Vf(_mm_cvtepi32_ps(_mm_srai_epi32::<16>(_mm_unpacklo_epi16(x, x))))
        }
    }
    /// Four interleaved stereo frames, split.
    /// # Safety
    /// `p` is readable for eight values.
    #[inline(always)]
    pub unsafe fn load_stereo(p: *const f32) -> (Vf, Vf) {
        unsafe {
            let (x, y) = (_mm_loadu_ps(p), _mm_loadu_ps(p.add(4)));
            (
                Vf(_mm_shuffle_ps::<0b10_00_10_00>(x, y)),
                Vf(_mm_shuffle_ps::<0b11_01_11_01>(x, y)),
            )
        }
    }
    /// self * b + c, rounded twice.
    #[inline(always)]
    pub fn mul_add(self, b: Vf, c: Vf) -> Vf {
        self * b + c
    }
    #[inline(always)]
    pub fn min(self, o: Vf) -> Vf {
        Vf(unsafe { _mm_min_ps(self.0, o.0) })
    }
    #[inline(always)]
    pub fn max(self, o: Vf) -> Vf {
        Vf(unsafe { _mm_max_ps(self.0, o.0) })
    }
    #[inline(always)]
    pub fn floor(self) -> Vf {
        unsafe {
            let t = _mm_cvtepi32_ps(_mm_cvttps_epi32(self.0));
            Vf(_mm_sub_ps(t, _mm_and_ps(_mm_cmpgt_ps(t, self.0), _mm_set1_ps(1.0))))
        }
    }
    /// self * 2^n for whole n.
    #[inline(always)]
    pub fn ldexp(self, n: Vf) -> Vf {
        Vf(unsafe {
            _mm_castsi128_ps(_mm_add_epi32(
                _mm_castps_si128(self.0),
                _mm_slli_epi32::<23>(_mm_cvttps_epi32(n.0)),
            ))
        })
    }
    /// Whether any lane is above `x`.
    #[inline(always)]
    pub fn any_above(self, x: f32) -> bool {
        unsafe { _mm_movemask_ps(_mm_cmplt_ps(_mm_set1_ps(x), self.0)) != 0 }
    }
    #[inline(always)]
    pub fn sum(self) -> f32 {
        unsafe {
            let s = _mm_add_ps(self.0, _mm_movehl_ps(self.0, self.0));
            _mm_cvtss_f32(_mm_add_ss(s, _mm_shuffle_ps::<1>(s, s)))
        }
    }
    /// Lane k of the result: the sum of the k-th argument's lanes.
    #[inline(always)]
    pub fn sums(v: [Vf; 4]) -> Vf {
        let [a, b, c, d] = Vf::transpose(v);
        (a + b) + (c + d)
    }
    #[inline(always)]
    pub fn transpose(v: [Vf; 4]) -> [Vf; 4] {
        let [mut a, mut b, mut c, mut d] = v.map(|x| x.0);
        unsafe { _MM_TRANSPOSE4_PS(&mut a, &mut b, &mut c, &mut d) };
        [Vf(a), Vf(b), Vf(c), Vf(d)]
    }
}

/// Four read positions, 32 integer and 32 fraction bits.
#[derive(Clone, Copy)]
pub struct Vp(__m128i, __m128i);

impl Add for Vp {
    type Output = Vp;
    #[inline(always)]
    fn add(self, o: Vp) -> Vp {
        unsafe { Vp(_mm_add_epi64(self.0, o.0), _mm_add_epi64(self.1, o.1)) }
    }
}

const FRACTION: f32 = 1.0 / 16_777_216.0;

impl Vp {
    /// # Safety
    /// `p` is readable for four values.
    #[inline(always)]
    pub unsafe fn load(p: *const i64) -> Vp {
        unsafe { Vp(_mm_loadu_si128(p.cast()), _mm_loadu_si128(p.add(2).cast())) }
    }
    /// # Safety
    /// `p` is writable for four values.
    #[inline(always)]
    pub unsafe fn store(self, p: *mut i64) {
        unsafe {
            _mm_storeu_si128(p.cast(), self.0);
            _mm_storeu_si128(p.add(2).cast(), self.1);
        }
    }
    /// The whole frames.
    #[inline(always)]
    pub fn frames(self) -> [i32; 4] {
        let mut o = [0; 4];
        unsafe {
            let x = _mm_shuffle_ps::<0b11_01_11_01>(_mm_castsi128_ps(self.0), _mm_castsi128_ps(self.1));
            _mm_storeu_si128(o.as_mut_ptr().cast(), _mm_castps_si128(x));
        }
        o
    }
    #[inline(always)]
    fn low(self) -> __m128i {
        unsafe {
            _mm_castps_si128(_mm_shuffle_ps::<0b10_00_10_00>(
                _mm_castsi128_ps(self.0),
                _mm_castsi128_ps(self.1),
            ))
        }
    }
    /// The fraction in [0, 1), its top 24 bits.
    #[inline(always)]
    pub fn fraction(self) -> Vf {
        Vf(unsafe { _mm_mul_ps(_mm_cvtepi32_ps(_mm_srli_epi32::<8>(self.low())), _mm_set1_ps(FRACTION)) })
    }
    /// A kernel row's offset (the fraction's top `PHASE_BITS` bits times `stride`) and the fraction's next 24 bits in [0, 1).
    #[inline(always)]
    pub fn row(self, stride: u32) -> ([i32; 4], Vf) {
        let mut row = [0; 4];
        unsafe {
            let lo = self.low();
            // 16-bit products: phase x stride is far below 32768
            let r = _mm_madd_epi16(
                _mm_srli_epi32::<{ 32 - PHASE_BITS as i32 }>(lo),
                _mm_set1_epi32(stride as i32),
            );
            _mm_storeu_si128(row.as_mut_ptr().cast(), r);
            let u = _mm_and_si128(
                _mm_srli_epi32::<{ 8 - PHASE_BITS as i32 }>(lo),
                _mm_set1_epi32(0xff_ffff),
            );
            (row, Vf(_mm_mul_ps(_mm_cvtepi32_ps(u), _mm_set1_ps(FRACTION))))
        }
    }
}
