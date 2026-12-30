// SPDX-License-Identifier: AGPL-3.0-or-later
//! A sound's audio: its waveforms expanded into regions, each sample reference resolved to a record (through the caller,
//! or taken from a sound of the process that holds it), the records read ahead in one batch and their headers read in
//! ascending order, and for each region what stays in memory and what streams (docs/design.md, "Streaming"). Main thread.
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

use oscairn_sample_playback::view::{Loop, GUARD_POST, GUARD_PRE, OVERREAD};
use oscairn_sample_playback::SampleView;
use samplepack::pack::MAX_PACK;
use samplepack::waveform::{Waveform, MAX_BYTES};

use crate::lock;
use crate::pack::{Decoder, Found, Pack, Record};
use crate::streamer::Frames;

/// Frames from its start a region keeps in memory when it streams (the record's window, when that is longer).
pub const HEAD_FRAMES: u32 = 4096;
/// The longest forward loop past the head kept in memory whole.
pub const MAX_LOOP_BODY: u32 = 16384;

/// Whether `OSCAIRN_SAMPLER_TRACE=1` asks for a line on stderr for each sound prepared ([`Trace::print`]).
fn tracing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OSCAIRN_SAMPLER_TRACE").is_some_and(|v| v == "1"))
}

/// Milliseconds since the last call; 0, and no clock read, when nothing is traced.
pub struct Lap(Option<Instant>);

impl Lap {
    pub fn start() -> Self {
        Self(tracing().then(Instant::now))
    }
    pub fn ms(&mut self) -> f64 {
        let Some(from) = &mut self.0 else { return 0.0 };
        let now = Instant::now();
        now.duration_since(std::mem::replace(from, now)).as_secs_f64() * 1e3
    }
}

/// What preparing a sound took: counts, and milliseconds by part.
#[derive(Default)]
pub struct Trace {
    pub samples: usize,
    pub resolves: usize,
    pub waveforms: usize,
    pub waveform_bytes: usize,
    times: Vec<(&'static str, f64)>,
}

impl Trace {
    pub fn add(&mut self, part: &'static str, ms: f64) {
        match self.times.iter_mut().find(|(p, _)| *p == part) {
            Some((_, t)) => *t += ms,
            None => self.times.push((part, ms)),
        }
    }
    pub fn print(&self) {
        if !tracing() {
            return;
        }
        let ms = |part: &str| self.times.iter().find(|(p, _)| *p == part).map_or(0.0, |(_, t)| *t);
        let mut line = format!(
            "oscairn-sampler: loaded {} samples: {} resolved in {:.2} ms, {} from sounds held",
            self.samples,
            self.resolves,
            ms("resolve"),
            self.samples - self.resolves
        );
        let parts = [
            "parse", "expand", "held", "checks", "regions", "reads", "keep", "load", "compile", "hand",
        ];
        for part in parts.into_iter().chain(["total"]) {
            if part != "hand" || self.times.iter().any(|(p, _)| *p == part) {
                let _ = write!(line, " {part}={:.2}", ms(part)); // to a string: cannot fail
            }
        }
        let (files, bytes) = (self.waveforms, self.waveform_bytes);
        let _ = write!(
            line,
            " wf_resolves={files} wf_resolve={:.2} wf_opens={files} wf_bytes={bytes}",
            ms("wf_resolve")
        );
        for part in ["wf_read", "wf_match"] {
            let _ = write!(line, " {part}={:.2}", ms(part));
        }
        eprintln!("{line}");
    }
}

pub fn hex(id: &[u8; 32]) -> String {
    id.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}"); // to a string: cannot fail
        s
    })
}

/// One region of a sound to load: the sample index, its frame slice (`end == 0` means the sample's end), and its
/// optional forward loop (in frames from the region's start).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub sample: usize,
    pub start: u32,
    pub end: u32,
    pub looped: Option<Loop>,
}

/// One key bank read from a `.osw` waveform file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveformBank {
    pub keys: (u8, u8),
    pub velocities: (u8, u8),
    pub root: u8,
    pub transpose: i8,
    pub looped: Option<Loop>,
    pub sample: u16,
    pub tune: i32,
    pub level: i32,
    pub pan: i16,
    pub start: u32,
    pub end: u32,
}

/// A `.osw` waveform file parsed and verified against its id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveformFile {
    pub banks: Vec<WaveformBank>,
    pub samples: Vec<Vec<u8>>,
}

/// 64 lowercase hex digits as the 32 bytes of an id.
pub fn parse_id(s: &[u8]) -> Option<[u8; 32]> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut id = [0; 32];
    if s.len() != 64 {
        return None;
    }
    for (x, pair) in id.iter_mut().zip(s.chunks_exact(2)) {
        *x = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(id)
}

/// The id a reference `sample:<64 hex digits>` names.
pub fn sample_id(reference: &[u8]) -> Option<[u8; 32]> {
    reference.strip_prefix(b"sample:").and_then(parse_id)
}

fn read_waveform(path: &PathBuf, id: &[u8; 32], file: &mut Vec<u8>) -> Result<WaveformFile, String> {
    file.clear();
    let open = File::open(path).map_err(|_| format!("cannot open {}", path.display()))?;
    open.take(MAX_BYTES as u64 + 1)
        .read_to_end(file)
        .map_err(|_| format!("cannot read {}", path.display()))?;
    let w = Waveform::parse(file).map_err(|e| format!("not a valid waveform (samplepack status {})", e.code()))?;
    if w.id() != *id {
        return Err("the file holds another waveform".into());
    }
    let banks = (0..w.banks()).filter_map(|k| w.bank(k)).map(|b| WaveformBank {
        keys: (b.key_lo, b.key_hi),
        velocities: (b.vel_lo, b.vel_hi),
        root: b.root,
        transpose: b.transpose,
        looped: (b.loop_mode != 0).then_some(Loop {
            start: b.loop_start,
            end: b.loop_end,
        }),
        sample: b.sample,
        tune: b.tune,
        level: b.level,
        pan: b.pan,
        start: b.start,
        end: b.end,
    });
    let samples = w.samples().iter().map(|id| format!("sample:{}", hex(id)).into_bytes());
    Ok(WaveformFile {
        banks: banks.collect(),
        samples: samples.collect(),
    })
}

/// Reads and verifies each waveform file named by `ids` (`resolve` turns `waveform:<id>` into its path).
pub fn read_waveforms(
    ids: &[[u8; 32]],
    resolve: &dyn Fn(&str) -> Result<PathBuf, String>,
    trace: &mut Trace,
) -> Result<Vec<WaveformFile>, String> {
    let mut lap = Lap::start();
    let mut file = Vec::new(); // one buffer for every file
    let mut waveforms = Vec::with_capacity(ids.len());
    for id in ids {
        let reference = format!("waveform:{}", hex(id));
        let because = |e| format!("{reference}: {e}");
        let path = resolve(&reference).map_err(because)?;
        trace.add("wf_resolve", lap.ms());
        waveforms.push(read_waveform(&path, id, &mut file).map_err(because)?);
        trace.waveforms += 1;
        trace.waveform_bytes += file.len();
        trace.add("wf_read", lap.ms()); // with its parse
    }
    Ok(waveforms)
}

type Pcm = Arc<Vec<i16>>;

/// Frames of a record in memory: `count` from `from` on, with `pre` and `post` zero frames around them.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Span {
    /// The pack's path, compared as bytes (a path's component by component compare was a large part of a load, #30).
    pack: OsString,
    record: u64,
    from: u32,
    count: u32,
    pre: u32,
    post: u32,
}

/// The buffers in memory, for every sound of the process: a waveform many sounds use keeps one copy of each head and
/// loop body.
static BUFFERS: Mutex<BTreeMap<Span, Weak<Vec<i16>>>> = Mutex::new(BTreeMap::new());

fn remember(made: Vec<(Span, usize, Option<Pcm>)>) {
    let mut buffers = lock(&BUFFERS);
    buffers.retain(|_, b| b.strong_count() > 0);
    buffers.extend(
        made.into_iter()
            .filter_map(|(span, _, pcm)| Some((span, Arc::downgrade(&pcm?)))),
    );
}

/// The process's sounds, whose records are checked: a sample one of them holds is taken from it while its pack is the
/// one open at its path. Nothing else is kept: a record no sound holds is resolved and read again.
static HELD: Mutex<Vec<Weak<Samples>>> = Mutex::new(Vec::new());

/// What a sound's regions play.
pub struct Samples {
    /// One a sample reference.
    records: Vec<Record>,
    /// One a region.
    views: Vec<SampleView>,
}

/// What a region keeps in memory (indices of buffers) and what it streams.
struct Kept {
    frames: u32,
    head: u32,
    data: usize,
    body: Option<(Loop, usize)>,
    stream: Option<Frames>,
}

/// The buffers a sound needs: each its span, the sample it is of, and its audio once there.
#[derive(Default)]
struct Buffers {
    made: Vec<(Span, usize, Option<Pcm>)>,
    by_span: BTreeMap<Span, usize>,
}

impl Buffers {
    fn want(&mut self, sample: usize, record: &Record, frames: std::ops::Range<u32>, guards: (u32, u32)) -> usize {
        let (pack, at) = record.place();
        let (from, count) = (frames.start, frames.end - frames.start);
        let span = Span {
            pack: pack.as_os_str().to_owned(),
            record: at,
            from,
            count,
            pre: guards.0,
            post: guards.1,
        };
        *self.by_span.entry(span.clone()).or_insert_with(|| {
            let old = lock(&BUFFERS).get(&span).and_then(Weak::upgrade);
            self.made.push((span, sample, old));
            self.made.len() - 1
        })
    }
    fn pcm(&self, k: usize) -> Pcm {
        self.made[k].2.clone().unwrap_or_default()
    }
}

impl Samples {
    pub fn views(&self) -> &[SampleView] {
        &self.views
    }

    /// Calls `f` with everything it keeps in memory, an address and its bytes each: the audio of its regions, its packs'
    /// indices and its records' frame tables. What regions, sounds or instances share comes with the same address.
    pub fn each_part(&self, f: &mut dyn FnMut(usize, usize)) {
        for buffer in self.views.iter().flat_map(SampleView::buffers) {
            f(Arc::as_ptr(buffer) as usize, size_of_val(&buffer[..]));
        }
        self.records.iter().for_each(|r| r.each_part(f));
    }

    /// Loads a sound's audio for the given sample references and regions. `whole`: every region decoded into memory,
    /// nothing streams (for comparisons).
    pub fn load(
        samples: &[Vec<u8>],
        regions: &[Region],
        resolve: &dyn Fn(&str) -> Result<Found, String>,
        whole: bool,
        trace: &mut Trace,
    ) -> Result<Arc<Self>, String> {
        let (mut lap, mut all) = (Lap::start(), Lap::start());
        let records = records(samples, resolve, trace, &mut lap)?;

        let mut buffers = Buffers::default();
        let kept: Vec<Kept> = regions
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let record = records
                    .get(r.sample)
                    .ok_or_else(|| format!("region {i}: sample index {} out of range", r.sample))?;
                keep(r, record, whole, &mut buffers).ok_or_else(|| {
                    format!(
                        "{}: a region's start or end lies outside its sample",
                        name(&samples[r.sample])
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        trace.add("regions", lap.ms());

        read_missing(samples, &records, &mut buffers)?;
        trace.add("reads", lap.ms());

        let views = kept.into_iter().zip(regions).enumerate().map(|(i, (k, r))| {
            let info = records[r.sample].info();
            let view = SampleView::new(
                buffers.pcm(k.data),
                k.frames,
                k.head,
                info.channels as u8,
                info.rate as f32,
            )
            .and_then(|v| match k.body {
                Some((l, body)) => v.with_loop(l, Some(buffers.pcm(body))),
                None => Ok(v),
            });
            let view = view.map_err(|e| format!("region {i}: {e}"))?;
            Ok(match k.stream {
                Some(frames) => view.with_stream(Arc::new(frames)),
                None => view,
            })
        });
        let views = views.collect::<Result<_, String>>()?;
        remember(buffers.made);
        let samples = Arc::new(Self { records, views });
        let mut held = lock(&HELD);
        held.retain(|s| s.strong_count() > 0);
        held.push(Arc::downgrade(&samples));
        trace.add("keep", lap.ms());
        trace.add("load", all.ms());
        Ok(samples)
    }
}

fn name(reference: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(reference)
}

/// Each sample reference's record: from a sound that holds it, or resolved, read ahead with the others and checked.
fn records(
    samples: &[Vec<u8>],
    resolve: &dyn Fn(&str) -> Result<Found, String>,
    trace: &mut Trace,
    lap: &mut Lap,
) -> Result<Vec<Record>, String> {
    let others: Vec<Arc<Samples>> = lock(&HELD).iter().filter_map(Weak::upgrade).collect();
    let by_id: HashMap<&[u8; 32], &Record> = others.iter().flat_map(|s| &s.records).map(|r| (r.id(), r)).collect();
    let mut records: Vec<Option<Record>> = vec![None; samples.len()];
    let mut found: Vec<(usize, Found)> = Vec::new();
    let mut open: HashMap<*const Pack, bool> = HashMap::new();
    for (i, reference) in samples.iter().enumerate() {
        let known = sample_id(reference).and_then(|id| by_id.get(&id));
        // whether its pack is still the one open at its path, asked once a pack
        let current = |r: &&&Record| {
            *open
                .entry(Arc::as_ptr(r.pack()))
                .or_insert_with(|| Pack::open(r.pack().path()).is_ok_and(|p| Arc::ptr_eq(&p, r.pack())))
        };
        if let Some(&r) = known.filter(current) {
            records[i] = Some(r.clone());
            continue;
        }
        trace.add("held", lap.ms());
        let reference = name(reference);
        found.push((i, resolve(&reference).map_err(|e| format!("{reference}: {e}"))?));
        trace.add("resolve", lap.ms());
    }
    trace.add("held", lap.ms());
    (trace.samples, trace.resolves) = (samples.len(), found.len());
    found.sort_by(|(_, a), (_, b)| a.place().cmp(&b.place()));
    for (_, f) in &found {
        f.hint();
    }
    for (i, f) in found {
        records[i] = Some(f.check().map_err(|e| format!("{}: {e}", name(&samples[i])))?);
    }
    trace.add("checks", lap.ms());
    Ok(records.into_iter().flatten().collect()) // every one is set by now
}

/// What a region keeps in memory and what it streams; `None` when its frames lie outside its record.
fn keep(r: &Region, record: &Record, whole: bool, buffers: &mut Buffers) -> Option<Kept> {
    let info = record.info();
    // a key bank may play part of its sample: frames start..end of the record
    let (start, end) = (r.start, if r.end == 0 { info.frames } else { r.end });
    if start >= end || end > info.frames {
        return None;
    }
    let frames = end - start;
    // the window holds frames from 0
    let head = if start == 0 {
        HEAD_FRAMES.max(info.window_frames)
    } else {
        HEAD_FRAMES
    };
    // a block of these sizes fits a ring
    let streams = !whole && matches!(info.block_size, 256 | 512 | 1024) && frames > head;
    // a loop outside the region is refused when the sound is compiled
    let looped = r.looped.filter(|l| l.start < l.end && l.end <= frames);
    if !streams || (r.looped.is_some() && looped.is_none()) {
        let data = buffers.want(r.sample, record, start..end, (GUARD_PRE, GUARD_POST));
        return Some(Kept {
            frames,
            head: frames,
            data,
            body: None,
            stream: None,
        });
    }
    let data = buffers.want(r.sample, record, start..start + head, (GUARD_PRE, OVERREAD));
    let mut kept = Kept {
        frames,
        head,
        data,
        body: None,
        stream: None,
    };
    let stream = |stop, looped, tail| {
        Some(Frames {
            record: record.clone(),
            start,
            head,
            stop,
            looped,
            tail,
        })
    };
    match looped {
        Some(l) if l.end <= head => {} // the loop lies in the head: nothing streams
        Some(l) if l.end - l.start <= MAX_LOOP_BODY => {
            // the body kept whole; the frames before it stream once
            kept.body = Some((
                l,
                buffers.want(r.sample, record, start + l.start..start + l.end, (0, OVERREAD)),
            ));
            if l.start > head {
                kept.stream = stream(l.start, None, false);
            }
        }
        Some(l) => kept.stream = stream(l.end, Some(l), false), // too long to keep: the stream plays the loop too
        None => kept.stream = stream(frames, None, true),
    }
    Some(kept)
}

/// Reads the buffers no other sound had, after a second read-ahead batch for what lies past the windows, in ascending
/// order. A buffer larger than the largest pack is refused: a pack of a few MB can state billions of frames.
fn read_missing(samples: &[Vec<u8>], records: &[Record], buffers: &mut Buffers) -> Result<(), String> {
    let mut missing: Vec<_> = buffers.made.iter_mut().filter(|(.., pcm)| pcm.is_none()).collect();
    missing.sort_by(|(a, ..), (b, ..)| a.cmp(b));
    for (span, sample, _) in &missing {
        records[*sample].hint(span.from, span.count);
    }
    let mut decoder = Decoder::new();
    for (span, sample, pcm) in missing {
        let record = &records[*sample];
        let c = record.info().channels as usize;
        let frames = u64::from(span.pre) + u64::from(span.count) + u64::from(span.post);
        if frames * c as u64 * 2 > MAX_PACK as u64 {
            return Err(format!("{}: too long to keep in memory", name(&samples[*sample])));
        }
        let mut buffer = vec![0; frames as usize * c];
        let frames = &mut buffer[span.pre as usize * c..][..span.count as usize * c];
        record.read(span.from, frames, &mut decoder).map_err(|_| {
            format!(
                "{}: cannot read {}",
                name(&samples[*sample]),
                Path::new(&span.pack).display()
            )
        })?;
        *pcm = Some(Arc::new(buffer));
    }
    Ok(())
}
