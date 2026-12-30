// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stress tests for Streamer lifecycle, concurrent pool add/remove, and offline waiter wakeup on shutdown.
//! Kept in its own integration test binary because it exercises the process-wide `hooks::stall` hook.
use std::path::{Path, PathBuf};

use oscairn_sample_io::loader::Trace;
use oscairn_sample_io::{Found, Region, Samples, Streamer};
use oscairn_sample_playback::simd::Vf;
use oscairn_sample_playback::{Heads, Hermite, Reader, Window, PIECE};

fn sweep() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sweep.osp")
}

#[test]
fn rapid_streamer_lifecycle_and_concurrent_pools_shutdown_cleanly() {
    let samples = [b"sweep.osp".to_vec()];
    let region = Region {
        sample: 0,
        start: 0,
        end: 0,
        looped: None,
    };
    let loaded = Samples::load(
        &samples,
        &[region],
        &|_| Found::only(&sweep()),
        false,
        &mut Trace::default(),
    )
    .unwrap();
    let view = loaded.views()[0].clone();
    assert!(view.streams());

    // Rapid single-instance open/stream/close cycles.
    for _ in 0..30 {
        let (streamer, mut streams) = Streamer::with_capacity(16).unwrap();
        // SAFETY: `view` outlives `reader`.
        let mut reader = unsafe { Reader::start(&view, &mut streams) }.unwrap();
        let mut heads = Heads::<4>::default();
        heads.start(0);
        heads.set_step(0, 1.0, 0, true);
        let mut window = Window::default();
        let _ = heads.feed::<Hermite, 1>(0, &mut reader, &mut streams, PIECE, &mut window);
        if streams.take_wake() {
            streamer.wake();
        }
        reader.stop(&mut streams);
        if streams.take_wake() {
            streamer.wake();
        }
        drop(streamer);
    }

    // Concurrent multi-thread pool add/remove while streaming (simulates rapid model swaps).
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let v = view.clone();
            std::thread::spawn(move || {
                for _ in 0..15 {
                    let (streamer, mut streams) = Streamer::with_capacity(16).unwrap();
                    // SAFETY: `v` outlives `reader`.
                    let mut reader = unsafe { Reader::start(&v, &mut streams) }.unwrap();
                    let mut heads = Heads::<4>::default();
                    heads.start(0);
                    heads.set_step(0, 1.0, 0, true);
                    let mut window = Window::default();
                    for _ in 0..4 {
                        let base = heads.feed::<Hermite, 1>(0, &mut reader, &mut streams, PIECE, &mut window);
                        let bases = [base, heads.idle::<1>(1), heads.idle::<1>(2), heads.idle::<1>(3)];
                        let mut out = [[Vf::splat(0.0); PIECE]; 1];
                        // SAFETY: `bases` came from `feed`/`idle` above.
                        unsafe { heads.fetch::<Hermite, 1>(0, PIECE, &bases, || Vf::splat(1.0), &mut out) };
                        if streams.take_wake() {
                            streamer.wake();
                        }
                    }
                    reader.stop(&mut streams);
                    drop(streamer);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }

    // Dropping a Streamer while an offline render thread is waiting must wake it immediately (not wait 2s).
    let (streamer, mut streams) = Streamer::with_capacity(16).unwrap();
    streams.offline_switch().set(true);
    oscairn_sample_io::hooks::stall(true);
    let started = std::time::Instant::now();
    let waiter = std::thread::spawn(move || {
        // SAFETY: `view` outlives `reader`.
        let mut reader = unsafe { Reader::start(&view, &mut streams) }.unwrap();
        let mut heads = Heads::<4>::default();
        heads.start(0);
        heads.set_step(0, 32.0, 0, true);
        let mut window = Window::default();
        for _ in 0..300 {
            let base = heads.feed::<Hermite, 1>(0, &mut reader, &mut streams, PIECE, &mut window);
            let bases = [base, heads.idle::<1>(1), heads.idle::<1>(2), heads.idle::<1>(3)];
            let mut out = [[Vf::splat(0.0); PIECE]; 1];
            // SAFETY: `bases` came from `feed`/`idle` above.
            unsafe { heads.fetch::<Hermite, 1>(0, PIECE, &bases, || Vf::splat(1.0), &mut out) };
        }
        reader.stop(&mut streams);
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    drop(streamer);
    waiter.join().unwrap();
    oscairn_sample_io::hooks::stall(false);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1000),
        "dropping Streamer took too long to wake offline waiter: {:?}",
        started.elapsed()
    );
}
