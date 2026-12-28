// SPDX-License-Identifier: AGPL-3.0-or-later
//! The float functions the engine uses, as methods: std's own with the `std` feature; without it this trait, on the libm
//! crate. Import it as `#[cfg(not(feature = "std"))] use ...::math::Real as _;`.

pub trait Real: Sized {
    fn floor(self) -> Self;
    fn ceil(self) -> Self;
    fn round(self) -> Self;
    fn sqrt(self) -> Self;
    fn sin(self) -> Self;
    fn asin(self) -> Self;
    fn exp(self) -> Self;
    fn exp2(self) -> Self;
    fn ln(self) -> Self;
    fn log2(self) -> Self;
    fn log10(self) -> Self;
    fn powf(self, y: Self) -> Self;
}

macro_rules! real {
    ($t:ty, $($method:ident $f:ident),* ; $pow:ident) => {
        impl Real for $t {
            $(#[inline] fn $method(self) -> $t { libm::$f(self) })*
            #[inline]
            fn powf(self, y: $t) -> $t { libm::$pow(self, y) }
        }
    };
}
real!(f64, floor floor, ceil ceil, round round, sqrt sqrt, sin sin, asin asin, exp exp, exp2 exp2, ln log, log2 log2, log10 log10; pow);
real!(f32, floor floorf, ceil ceilf, round roundf, sqrt sqrtf, sin sinf, asin asinf, exp expf, exp2 exp2f, ln logf, log2 log2f, log10 log10f; powf);
