// SPDX-License-Identifier: AGPL-3.0-or-later
//! Against sweep.osp, a pack of one generated sample: 30,000 frames, mono, 44.1 kHz (see [`pcm`]).
use std::path::{Path, PathBuf};
use std::sync::Arc;

use oscairn_sample_io::loader::Trace;
use oscairn_sample_io::pack::Decoder;
use oscairn_sample_io::{Found, Pack, Region, Samples, Streamer};
use oscairn_sample_playback::simd::Vf;
use oscairn_sample_playback::view::Loop;
use oscairn_sample_playback::{Heads, Hermite, Reader, Window, PIECE};
use samplepack::hash::Crc32c;
use samplepack::pack::{trailer_len, write_pack_header, write_trailer, IndexEntry, MAX_PACK, PAGE};

const FRAMES: usize = 30_000;

fn sweep() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sweep.osp")
}

/// What the pack was made from; rounding the sines may differ by a step between maths libraries.
fn pcm(i: usize) -> i16 {
    let i = i as f64;
    (9000.0 * (i * i / 60000.0).sin() + 2000.0 * (i / 7.0).sin()) as i16
}

#[test]
fn a_record_reads_from_any_frame() {
    let record = Found::only(&sweep()).unwrap().check().unwrap();
    assert_eq!(
        (record.info().frames, record.info().channels, record.info().rate),
        (FRAMES as u32, 1, 44100)
    );
    let mut decoder = Decoder::new();
    for (from, count) in [(0, FRAMES), (1, 10), (4095, 2), (12_345, 9_000), (FRAMES - 1, 1)] {
        let mut out = vec![0; count];
        record.read(from as u32, &mut out, &mut decoder).unwrap();
        assert!(
            out.iter().enumerate().all(|(k, x)| x.abs_diff(pcm(from + k)) <= 1),
            "{from} {count}"
        );
    }
}

#[test]
fn a_sample_is_found_by_id_at_its_offset() {
    let pack = Pack::open(&sweep()).unwrap();
    assert!(Arc::ptr_eq(&pack, &Pack::open(&sweep()).unwrap()));
    let (id, _) = pack.samples().next().unwrap();
    assert!(Found::at(&sweep(), 4096, &id, 0, 0).is_ok());
    assert!(Found::at(&sweep(), 8192, &id, 0, 0).is_err());
    assert!(Found::at(&sweep(), 4096, &[0; 32], 0, 0).is_err());
    assert!(Pack::open(Path::new("none.osp")).unwrap_err().contains("cannot open"));
    assert!(Pack::open(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .unwrap_err()
        .contains("not a valid"));
}

fn region(looped: Option<Loop>) -> Region {
    Region {
        sample: 0,
        start: 0,
        end: 0,
        looped,
    }
}

fn load(r: Region, whole: bool) -> Result<Arc<Samples>, String> {
    let samples = [b"sweep.osp".to_vec()];
    Samples::load(&samples, &[r], &|_| Found::only(&sweep()), whole, &mut Trace::default())
}

/// Streamed audio is the audio decoded whole: a one-shot to past its end, a loop kept in memory, and one that streams.
#[test]
fn streams_play_what_the_whole_sample_does() {
    let (streamer, mut streams) = Streamer::new().unwrap();
    streams.offline_switch().set(true); // the reader waits for the I/O thread
    let cases = [
        ("one-shot", None),
        (
            "kept-loop",
            Some(Loop {
                start: 9000,
                end: 12000,
            }),
        ),
        ("streamed-loop", Some(Loop { start: 100, end: 29000 })),
    ];
    let step = 2.0_f64.powf(7.0 / 12.0) * (44_100.0 / 48_000.0);
    for (label, looped) in cases {
        let mut play = |whole| {
            let samples = load(region(looped), whole).unwrap();
            let mut view = samples.views()[0].clone();
            if let Some(l) = looped {
                if view.looped() != Some(l) {
                    view = view.with_loop(l, None).unwrap();
                }
            }
            assert_eq!(view.streams(), !whole, "{label}");
            // SAFETY: `view` stays alive until `reader` is stopped and dropped below.
            let mut reader = unsafe { Reader::start(&view, &mut streams) }.unwrap();
            let mut heads = Heads::<4>::default();
            heads.start(0);
            heads.set_step(0, step, 0, true);
            let mut window = Window::default();
            let mut rendered = vec![0.0_f32; 40_000];
            for chunk in rendered.chunks_mut(PIECE) {
                if reader.ended() {
                    break;
                }
                let n = chunk.len();
                let mut bases = [std::ptr::null(); 4];
                bases[0] = heads.feed::<Hermite, 1>(0, &mut reader, &mut streams, n, &mut window);
                for lane in 1..4 {
                    bases[lane] = heads.idle::<1>(lane);
                }
                let mut out = [[Vf::splat(0.0); PIECE]; 1];
                // SAFETY: `bases` came from `feed`/`idle` above for `Hermite`, `C = 1`, `n <= PIECE`.
                unsafe { heads.fetch::<Hermite, 1>(0, n, &bases, || Vf::splat(1.0), &mut out) };
                for (dst, v) in chunk.iter_mut().zip(&out[0][..n]) {
                    *dst = v.to_array()[0];
                }
                if streams.take_wake() {
                    streamer.wake();
                }
                assert!(!reader.late(), "{label}: stream fell behind");
            }
            reader.stop(&mut streams);
            if streams.take_wake() {
                streamer.wake();
            }
            rendered
        };
        let (whole, streamed) = (play(true), play(false));
        assert!(whole.iter().any(|x| x.abs() > 0.01), "{label}");
        assert!(whole == streamed, "{label}");
    }
}

#[test]
fn sounds_share_their_audio_and_faults_are_named() {
    let r = region(Some(Loop {
        start: 9000,
        end: 12000,
    }));
    let parts = |s: &Samples| {
        let mut parts = Vec::new();
        s.each_part(&mut |address, bytes| parts.push((address, bytes)));
        parts
    };
    let (a, b) = (load(r, false).unwrap(), load(r, false).unwrap());
    assert!(!parts(&a).is_empty() && parts(&a) == parts(&b));
    let far = Region {
        sample: 0,
        start: 0,
        end: 30001,
        looped: None,
    };
    assert!(load(far, false).is_err());
    let samples = [b"sweep.osp".to_vec()];
    let missing = Samples::load(&samples, &[r], &|_| Err("gone".into()), false, &mut Trace::default());
    assert!(missing
        .err()
        .is_some_and(|e| e.contains("sweep.osp") && e.contains("gone")));
}

/// A pack whose record passes every header check and states 2^32 - 1 mono frames in blocks of 4,096 (which do not
/// stream), one byte each: none decodes.
fn huge_pack() -> Vec<u8> {
    const BLOCKS: u32 = 1 << 20;
    let checked = 128 + 4 * (BLOCKS as usize + 1); // the fixed header, then the frame table
    let head = checked.next_multiple_of(PAGE);
    let length = head + BLOCKS as usize;
    let mut record = vec![0; length];
    let mut put = |at: usize, v: &[u8]| record[at..at + v.len()].copy_from_slice(v);
    put(0, b"OSPR");
    put(4, &1u16.to_le_bytes());
    put(8, &(length as u64).to_le_bytes());
    put(16, &(checked as u32).to_le_bytes());
    put(24, &(head as u32).to_le_bytes());
    put(80, &48_000u32.to_le_bytes());
    put(84, &[1, 16]); // channels, bits
    for (at, v) in [
        (88, u32::MAX),
        (96, 4096),
        (100, BLOCKS),
        (104, BLOCKS),
        (108, 1),
        (112, 1),
    ] {
        put(at, &v.to_le_bytes());
    }
    (0..=BLOCKS).for_each(|i| put(128 + 4 * i as usize, &i.to_le_bytes()));
    let mut crc = Crc32c::new(); // its own field is still 0
    crc.update(&record[..20]);
    crc.update(&[0; 4]);
    crc.update(&record[24..checked]);
    record[20..24].copy_from_slice(&crc.finish().to_le_bytes());

    let mut pack = vec![0; PAGE];
    write_pack_header(&mut pack).unwrap();
    let entry = IndexEntry {
        id: [0; 32],
        offset: PAGE as u64,
        length: length as u64,
        preload: head as u64,
    };
    pack.extend(record);
    let mut trailer = vec![0; trailer_len(1).unwrap()];
    write_trailer(&[entry], pack.len() as u64, &mut trailer).unwrap();
    pack.extend(trailer);
    pack
}

#[test]
fn a_region_too_long_for_memory_is_refused() {
    let path = std::env::temp_dir().join(format!("oscairn-huge-{}.osp", std::process::id()));
    std::fs::write(&path, huge_pack()).unwrap();
    let samples = [b"sweep.osp".to_vec()];
    let load = |end| {
        let r = Region {
            sample: 0,
            start: 0,
            end,
            looped: None,
        };
        Samples::load(&samples, &[r], &|_| Found::only(&path), false, &mut Trace::default()).map(|s| s.views().len())
    };
    // 0 is the sample's end, whose guards take the count past 2^32; then the first count over the limit with them
    let over = (MAX_PACK / 2) as u32 - 32 - 1024 + 1;
    let results = [0, u32::MAX - 1056, over, 1000].map(load);
    std::fs::remove_file(&path).unwrap();
    for refused in &results[..3] {
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("too long to keep in memory")),
            "{refused:?}"
        );
    }
    assert_eq!(results[3], Ok(1)); // a short part of the same sample loads
}

#[test]
fn corrupt_osp_files_and_edge_reads_never_panic() {
    let valid = std::fs::read(sweep()).unwrap();
    let dir = std::env::temp_dir().join(format!("oscairn-corrupt-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);

    let mut seed = 0xD1B5_4A32_D192_ED03u64;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    // Truncated and randomly mutated .osp files must fail cleanly or recover without panicking.
    for (i, cut) in [0usize, 1, 31, 32, PAGE - 1, PAGE, PAGE + 128, valid.len() - 1]
        .into_iter()
        .enumerate()
    {
        let p = dir.join(format!("trunc-{i}.osp"));
        std::fs::write(&p, &valid[..cut.min(valid.len())]).unwrap();
        let _ = Pack::open(&p);
        let _ = Found::only(&p);
        let _ = std::fs::remove_file(&p);
    }

    for i in 0..40 {
        let mut buf = valid.clone();
        for _ in 0..(1 + (next_u64() as usize % 6)) {
            let at = next_u64() as usize % buf.len();
            buf[at] ^= (next_u64() & 0xFF).max(1) as u8;
        }
        let p = dir.join(format!("mut-{i}.osp"));
        std::fs::write(&p, &buf).unwrap();
        if let Ok(found) = Found::only(&p) {
            if let Ok(rec) = found.check() {
                let mut d = Decoder::new();
                let mut out = [0i16; 64];
                let _ = rec.read(0, &mut out, &mut d);
            }
        }
        let _ = std::fs::remove_file(&p);
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Edge cases on Record::read (empty out, from near u32::MAX) and out-of-range Region::sample.
    let record = Found::only(&sweep()).unwrap().check().unwrap();
    let mut decoder = Decoder::new();
    record.read(0, &mut [], &mut decoder).unwrap();
    let mut tail = [0i16; 16];
    record.read(u32::MAX - 4, &mut tail, &mut decoder).unwrap();
    assert_eq!(tail, [0i16; 16]);

    let samples = [b"sweep.osp".to_vec()];
    let bad_region = Region {
        sample: 5,
        start: 0,
        end: 0,
        looped: None,
    };
    let err = Samples::load(
        &samples,
        &[bad_region],
        &|_| Found::only(&sweep()),
        false,
        &mut Trace::default(),
    )
    .err()
    .unwrap();
    assert!(err.contains("out of range"), "{err}");
}

#[test]
fn found_at_works_when_pack_ids_are_not_in_file_order_and_rejects_duplicate_ids() {
    let valid = std::fs::read(sweep()).unwrap();
    let orig = Pack::open(&sweep()).unwrap();
    let (_, found0) = orig.samples().next().unwrap();
    let rec0 = found0.check().unwrap();
    let rec_len = rec0.info().length as usize;
    let rec_bytes = &valid[PAGE..PAGE + rec_len];

    // Two records in file order with descending SampleIds (0xFF.. before 0x01..).
    let id_hi = [0xFFu8; 32];
    let id_lo = [0x01u8; 32];
    let make_pack = |id_a: [u8; 32], id_b: [u8; 32]| {
        let mut pack = vec![0u8; PAGE];
        write_pack_header(&mut pack).unwrap();
        let off_a = pack.len() as u64;
        pack.extend_from_slice(rec_bytes);
        let off_b = pack.len() as u64;
        pack.extend_from_slice(rec_bytes);
        let preload = u64::from(rec0.info().head_len) + u64::from(rec0.info().window_bytes);
        let entries = [
            IndexEntry {
                id: id_a,
                offset: off_a,
                length: rec_len as u64,
                preload,
            },
            IndexEntry {
                id: id_b,
                offset: off_b,
                length: rec_len as u64,
                preload,
            },
        ];
        let mut trailer = vec![0u8; trailer_len(entries.len()).unwrap()];
        write_trailer(&entries, pack.len() as u64, &mut trailer).unwrap();
        pack.extend(trailer);
        (pack, off_a, off_b)
    };

    let dir = std::env::temp_dir().join(format!("oscairn-index-order-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);

    let (bytes, off_a, off_b) = make_pack(id_hi, id_lo);
    let p_unsorted = dir.join("unsorted-ids.osp");
    std::fs::write(&p_unsorted, &bytes).unwrap();
    assert!(
        Found::at(&p_unsorted, off_a, &id_hi, 0, 0).is_ok(),
        "Found::at missed first record when IDs are not in file order"
    );
    assert!(
        Found::at(&p_unsorted, off_b, &id_lo, 0, 0).is_ok(),
        "Found::at missed second record when IDs are not in file order"
    );

    let (dup_bytes, _, _) = make_pack(id_hi, id_hi);
    let p_dup = dir.join("dup-ids.osp");
    std::fs::write(&p_dup, &dup_bytes).unwrap();
    assert!(Pack::open(&p_dup).is_err(), "duplicate IDs in trailer must be rejected");

    let _ = std::fs::remove_dir_all(&dir);
}
