// SPDX-License-Identifier: AGPL-3.0-or-later
//! The lane loop against a scalar model of what it computes: every kind of region, at several steps.
use std::sync::Arc;

use oscairn_sample_playback::bank::BANK;
use oscairn_sample_playback::interp::{kernel_for, kernel_tap, Interpolator, KERNEL_BANK, KERNEL_FLOATS, PHASES, TAPS};
use oscairn_sample_playback::simd::{Vf, W};
use oscairn_sample_playback::stream::{
    pool_bytes_for, streams, IoState, Source, Stream, Streams, StreamsIo, POOL_BYTES, RING_FRAMES, STREAMS,
};
use oscairn_sample_playback::view::{Loop, ViewError, GUARD_POST, GUARD_PRE, OVERREAD};
use oscairn_sample_playback::{Heads, Hermite, Reader, SampleView, Sinc, Window, PIECE};

#[test]
fn the_bank_is_its_formula() {
    for k in 0..KERNEL_BANK {
        for phase in 0..=PHASES {
            for tap in 0..TAPS {
                let bank = f64::from(BANK.0[k * KERNEL_FLOATS + phase * TAPS + tap]);
                assert!(
                    (bank - kernel_tap(k, phase, tap)).abs() < 1e-7,
                    "kernel {k} row {phase} tap {tap}"
                );
            }
        }
    }
    assert_eq!(kernel_for(1.0), 0);
    assert_eq!(kernel_for(0.0), ((KERNEL_BANK - 1) * KERNEL_FLOATS) as i32);
}

fn noise(frames: usize, channels: usize) -> Vec<i16> {
    let mut x = 1u32;
    (0..frames * channels)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 16) as i16
        })
        .collect()
}

/// Virtual frame `x` of a region.
fn at(pcm: &[i16], channels: usize, l: Option<Loop>, x: i64, c: usize) -> f64 {
    let frames = (pcm.len() / channels) as i64;
    let x = match l {
        Some(l) if x >= i64::from(l.start) => {
            i64::from(l.start) + (x - i64::from(l.start)) % i64::from(l.end - l.start)
        }
        _ => x,
    };
    if (0..frames).contains(&x) {
        f64::from(pcm[x as usize * channels + c])
    } else {
        0.0
    }
}

/// What the I/O thread would do, for a source of plain frames: the region's from the head on, or round its loop.
struct Plain {
    pcm: Vec<i16>,
    channels: usize,
    head: i64,
    looped: Option<Loop>,
}

fn supply(io: &mut StreamsIo, unit: usize) {
    for k in 0..STREAMS {
        if matches!(io.poll(k), IoState::Free) {
            continue;
        }
        while io.room(k).0 >= unit {
            let s: &Plain = io.source(k).unwrap();
            let from = s.head + WRITTEN.with(|w| w.get());
            let block: Vec<i16> = (0..unit * s.channels)
                .map(|i| {
                    at(
                        &s.pcm,
                        s.channels,
                        s.looped,
                        from + (i / s.channels) as i64,
                        i % s.channels,
                    ) as i16
                })
                .collect();
            let c = s.channels;
            io.write(k, unit, |f, ch| block[f * c + ch]);
            WRITTEN.with(|w| w.set(w.get() + unit as i64));
        }
    }
}
thread_local!(static WRITTEN: std::cell::Cell<i64> = const { std::cell::Cell::new(0) });

fn play<I: Interpolator, const C: usize>(pcm: &[i16], view: &SampleView, l: Option<Loop>, step: f64, frames: usize) {
    let (mut pool, mut io) = streams(None);
    WRITTEN.with(|w| w.set(0));
    let mut heads = Heads::<8>::default();
    // SAFETY: the view outlives the reader
    let mut reader = unsafe { Reader::start(view, &mut pool) }.unwrap();
    let kernel = kernel_for(0.5);
    heads.start(1);
    heads.set_step(1, step, kernel, true);
    let mut window = Window::default();
    let exact_step = (step * 4_294_967_296.0).round() as i64;
    let mut pos = 0i64;
    let mut done = 0;
    while done < frames {
        supply(&mut io, 512);
        let n = (1 + done % PIECE).min(frames - done);
        let base = heads.feed::<I, C>(1, &mut reader, &mut pool, n, &mut window);
        let bases = [heads.idle::<C>(0), base, heads.idle::<C>(2), heads.idle::<C>(3)];
        let mut out = [[Vf::zero(); PIECE]; C];
        // SAFETY: the bases were made just above
        unsafe { heads.fetch::<I, C>(0, n, &bases, || Vf::splat(1.0), &mut out) };
        assert!(
            !reader.late(),
            "the stream fell behind at {done}, step {step}, loop {l:?}, frame {}",
            pos >> 32
        );
        for s in 0..n {
            let (ix, frac) = (pos >> 32, (pos & 0xffff_ffff) as f64 / 4_294_967_296.0);
            for (c, out) in out.iter().enumerate() {
                let want: f64 = if I::BEHIND == 1 {
                    let [a, b, d, e] = [-1, 0, 1, 2].map(|k| at(pcm, C, l, ix + k, c));
                    let (c1, c2) = (0.5 * (d - a), a - 2.5 * b + 2.0 * d - 0.5 * e);
                    let c3 = 0.5 * (e - a) + 1.5 * (b - d);
                    ((c3 * frac + c2) * frac + c1) * frac + b
                } else {
                    let row = (frac * PHASES as f64) as usize;
                    let u = frac * PHASES as f64 - row as f64;
                    let tap = |r: usize, t| f64::from(BANK.0[kernel as usize + r * TAPS + t]);
                    (0..TAPS)
                        .map(|t| {
                            let k = tap(row, t) + u * (tap(row + 1, t) - tap(row, t));
                            k * at(pcm, C, l, ix + t as i64 - I::BEHIND as i64, c)
                        })
                        .sum()
                };
                let got = out[s].to_array();
                assert!(
                    (f64::from(got[1]) - want).abs() < 0.05,
                    "step {step} frame {done}+{s}: {} not {want}",
                    got[1]
                );
                assert_eq!([got[0], got[2], got[3]], [0.0; W - 1], "idle voices are silent");
            }
            pos += exact_step;
        }
        done += n;
        if reader.ended() {
            break; // the guard frames cover one piece past the end
        }
    }
    assert_eq!(heads.position(1), pos);
    reader.stop(&mut pool);
    assert!(pool.take_wake() || !view.streams());
}

fn every_region<const C: usize>() {
    let frames = 30_000;
    let pcm = noise(frames, C);
    let rate = 44_100.0;
    let head = 4096usize;
    let in_head = |head: usize| {
        let mut d = vec![0; (GUARD_PRE as usize + head + OVERREAD as usize) * C];
        d[GUARD_PRE as usize * C..][..head * C].copy_from_slice(&pcm[..head * C]);
        SampleView::new(Arc::new(d), frames as u32, head as u32, C as u8, rate).unwrap()
    };
    let source = |looped| -> Source {
        Arc::new(Plain {
            pcm: pcm.clone(),
            channels: C,
            head: head as i64,
            looped,
        })
    };
    let short = Loop {
        start: 9_000,
        end: 9_037,
    };
    let long = Loop {
        start: 5_000,
        end: 29_000,
    };
    let mut body = pcm[short.start as usize * C..short.end as usize * C].to_vec();
    body.extend([7; OVERREAD as usize]);
    let whole = SampleView::whole(&pcm, C as u8, rate).unwrap();
    let cases = [
        (whole.clone(), None),
        (whole.clone().with_loop(short, None).unwrap(), Some(short)),
        (in_head(head).with_stream(source(None)), None),
        (
            in_head(head)
                .with_loop(short, Some(Arc::new(body)))
                .unwrap()
                .with_stream(source(None)),
            Some(short),
        ),
        (
            in_head(head)
                .with_loop(long, None)
                .unwrap()
                .with_stream(source(Some(long))),
            Some(long),
        ),
    ];
    for (view, l) in &cases {
        view.check().unwrap();
        for step in [0.31, 1.0, 1.4983, 7.3, 31.9] {
            let frames = if l.is_some() {
                20_000
            } else {
                (frames as f64 / step) as usize + 40
            };
            let frames = frames.min(20_000);
            play::<Sinc, C>(&pcm, view, *l, step, frames);
            play::<Hermite, C>(&pcm, view, *l, step, frames);
        }
    }
    assert_eq!(in_head(head).check(), Err(ViewError::Missing(head as u32)));
    assert_eq!(
        whole.clone().with_loop(Loop { start: 5, end: 40_000 }, None).err(),
        Some(ViewError::Loop)
    );
    let short_data = Arc::new(vec![0; frames * C]);
    assert_eq!(
        SampleView::new(short_data, frames as u32, frames as u32, C as u8, rate).err(),
        Some(ViewError::Short)
    );
}

#[test]
fn every_region_plays_as_the_model_mono() {
    every_region::<1>();
}

#[test]
fn every_region_plays_as_the_model_stereo() {
    every_region::<2>();
}

#[test]
fn a_stream_that_stops_is_reported_late_and_its_ring_comes_back() {
    let pcm = noise(30_000, 1);
    let mut d = vec![0; (GUARD_PRE + 4096 + OVERREAD) as usize];
    d[GUARD_PRE as usize..][..4096].copy_from_slice(&pcm[..4096]);
    let source: Source = Arc::new(());
    let view = SampleView::new(Arc::new(d), 30_000, 4096, 1, 44_100.0)
        .unwrap()
        .with_stream(source.clone());
    let (mut pool, mut io) = streams(None);
    let mut heads = Heads::<4>::default();
    let mut window = Window::default();
    // SAFETY: the view outlives the reader
    let mut reader = unsafe { Reader::start(&view, &mut pool) }.unwrap();
    heads.set_step(0, 1.0, 0, true);
    let mut played = 0;
    while !reader.late() {
        let base = heads.feed::<Sinc, 1>(0, &mut reader, &mut pool, PIECE, &mut window);
        let bases = [base, heads.idle::<1>(1), heads.idle::<1>(2), heads.idle::<1>(3)];
        // SAFETY: the bases were made just above
        unsafe { heads.fetch::<Sinc, 1>(0, PIECE, &bases, || Vf::splat(1.0), &mut [[Vf::zero(); PIECE]; 1]) };
        played += PIECE;
        assert!(played <= 4096 + RING_FRAMES, "never late");
    }
    reader.give_up();
    assert!(!reader.late());
    // every ring taken, then all of them back
    let taken: Vec<_> = std::iter::from_fn(|| pool.take(&source, 1)).collect();
    assert_eq!(taken.len(), STREAMS - 1);
    assert!((0..STREAMS).all(|k| matches!(io.poll(k), IoState::Started)));
    reader.stop(&mut pool);
    taken.into_iter().for_each(|id| pool.release(id));
    assert!((0..STREAMS).all(|k| matches!(io.poll(k), IoState::Free)));
    assert_eq!(
        Arc::strong_count(&source),
        2,
        "the I/O side dropped every ring's source"
    );
    assert!(pool.take(&source, 1).is_some());
}

#[test]
fn streams_with_capacity_and_pool_bytes_for() {
    assert_eq!(pool_bytes_for(STREAMS), POOL_BYTES);
    assert_eq!(pool_bytes_for(64), 64 * core::mem::size_of::<Stream>());
    assert_eq!(pool_bytes_for(256), 256 * core::mem::size_of::<Stream>());
    assert_eq!(pool_bytes_for(512), 512 * core::mem::size_of::<Stream>());

    // Zero clamps to 1.
    let (pool_zero, io_zero) = Streams::with_capacity(0, None);
    assert_eq!(pool_zero.capacity(), 1);
    assert_eq!(io_zero.capacity(), 1);

    // Non-128 capacities: allocate all rings, verify exhaustion, release/reclaim, and wraparound.
    for cap in [64usize, 256, 512] {
        let (mut pool, mut io) = Streams::with_capacity(cap, None);
        assert_eq!(pool.capacity(), cap);
        assert_eq!(io.capacity(), cap);

        let source: Source = Arc::new(cap);
        let taken: Vec<_> = std::iter::from_fn(|| pool.take(&source, 2)).collect();
        assert_eq!(taken.len(), cap, "cap {cap}: all rings allocated");
        assert!(pool.take(&source, 2).is_none(), "cap {cap}: pool exhausted");
        assert!((0..cap).all(|k| matches!(io.poll(k), IoState::Started)));
        assert!((0..cap).all(|k| io.source::<usize>(k) == Some(&cap)));

        // Release a subset including the last slot and first slot to test wraparound past `cap`.
        let subset = [0, cap / 2, cap - 1];
        for &idx in &subset {
            pool.release(taken[idx]);
        }
        for &idx in &subset {
            assert!(matches!(io.poll(idx), IoState::Free));
        }

        // Re-take those 3 rings (exercises next-cursor wraparound at `cap`).
        let retaken: Vec<_> = std::iter::from_fn(|| pool.take(&source, 2)).collect();
        assert_eq!(retaken.len(), subset.len());
        assert!(pool.take(&source, 2).is_none());

        // Release everything and verify all sources are dropped on the I/O side.
        for (idx, id) in taken.into_iter().enumerate() {
            if !subset.contains(&idx) {
                pool.release(id);
            }
        }
        for id in retaken {
            pool.release(id);
        }
        assert!((0..cap).all(|k| matches!(io.poll(k), IoState::Free)));
        assert_eq!(Arc::strong_count(&source), 1);
    }

    // Out-of-bounds indices on StreamsIo and overflow on pool_bytes_for never panic.
    let (mut pool, mut io) = Streams::with_capacity(2, None);
    assert!(matches!(io.poll(99), IoState::Free));
    assert!(io.source::<usize>(99).is_none());
    assert_eq!(io.room(99), (0, 0.0));
    io.write(99, 16, |_, _| 0);
    io.finish(99);
    assert_eq!(pool_bytes_for(usize::MAX), usize::MAX);
    // Mismatched StreamId from a larger pool is safely ignored on release.
    let (mut big, _big_io) = Streams::with_capacity(8, None);
    let src: Source = Arc::new(());
    let ids: Vec<_> = (0..8).filter_map(|_| big.take(&src, 1)).collect();
    pool.release(ids[7]);
}

#[test]
fn extreme_steps_nan_inf_and_invalid_views_never_panic() {
    // Zero-length, invalid channels, non-finite / non-positive rates.
    let pcm = noise(64, 2);
    assert_eq!(SampleView::whole(&[], 1, 44_100.0).err(), Some(ViewError::Empty));
    assert_eq!(SampleView::whole(&pcm, 0, 44_100.0).err(), Some(ViewError::Empty));
    assert_eq!(SampleView::whole(&pcm, 3, 44_100.0).err(), Some(ViewError::Empty));
    for bad_rate in [0.0_f32, -44_100.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(SampleView::whole(&pcm, 2, bad_rate).err(), Some(ViewError::Empty));
    }

    // Degenerate loops (start >= end, end > frames).
    let view = SampleView::whole(&pcm, 2, 44_100.0).unwrap();
    assert_eq!(
        view.clone().with_loop(Loop { start: 10, end: 10 }, None).err(),
        Some(ViewError::Loop)
    );
    assert_eq!(
        view.clone().with_loop(Loop { start: 20, end: 10 }, None).err(),
        Some(ViewError::Loop)
    );
    assert_eq!(
        view.clone().with_loop(Loop { start: 0, end: 65 }, None).err(),
        Some(ViewError::Loop)
    );

    // Loop body length u32 overflow check: frames = 2^31 + 100, head = 64, stereo, tiny body buffer.
    let head_buf = Arc::new(vec![0i16; (GUARD_PRE as usize + 64 + OVERREAD as usize) * 2]);
    let huge_view = SampleView::new(head_buf, 0x8000_0100, 64, 2, 44_100.0).unwrap();
    let tiny_body = Arc::new(vec![0i16; OVERREAD as usize]);
    assert_eq!(
        huge_view
            .with_loop(
                Loop {
                    start: 0,
                    end: 0x8000_0000,
                },
                Some(tiny_body),
            )
            .err(),
        Some(ViewError::Short)
    );

    // Extreme pitch ratios, NaN/Inf speeds, out-of-range kernels, ramping, and n = 0 piece.
    let (mut pool, _io) = streams(None);
    let mut heads = Heads::<4>::default();
    let mut window = Window::default();
    let looped_view = view.clone().with_loop(Loop { start: 4, end: 60 }, None).unwrap();
    // SAFETY: `looped_view` stays alive until `reader` is dropped below.
    let mut reader = unsafe { Reader::start(&looped_view, &mut pool) }.unwrap();
    heads.start(0);

    let extreme_steps = [
        f64::NAN,
        f64::NEG_INFINITY,
        f64::INFINITY,
        -100.0,
        -1e-9,
        0.0,
        1e-9,
        32.0,
        64.0,
        1e12,
        f64::MAX,
        f64::MIN,
    ];
    let extreme_kernels = [i32::MIN, -1, 0, 100, i32::MAX];

    for (idx, &step) in extreme_steps.iter().enumerate() {
        let kernel = extreme_kernels[idx % extreme_kernels.len()];
        for at_once in [true, false] {
            heads.set_step(0, step, kernel, at_once);
            for n in [0usize, 1, PIECE] {
                let base = heads.feed::<Sinc, 2>(0, &mut reader, &mut pool, n, &mut window);
                let bases = [base, heads.idle::<2>(1), heads.idle::<2>(2), heads.idle::<2>(3)];
                let mut out = [[Vf::zero(); PIECE]; 2];
                // SAFETY: `bases` came from `feed`/`idle` above for `Sinc`, `C = 2`, `n <= PIECE`.
                unsafe { heads.fetch::<Sinc, 2>(0, n, &bases, || Vf::splat(1.0), &mut out) };
                for ch in &out {
                    for v in &ch[..n] {
                        assert!(v.to_array().iter().all(|x| x.is_finite()));
                    }
                }
            }
            heads.hold(0);
        }
    }
    reader.stop(&mut pool);
}

const _: () = assert!(GUARD_POST as usize >= PIECE * 33);
