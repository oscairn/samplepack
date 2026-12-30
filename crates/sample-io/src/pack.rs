// SPDX-License-Identifier: AGPL-3.0-or-later
//! Sample packs. Each file is opened once per process, read-only, and shared by every instance and sound that uses it.
//! It is never mapped: its header, trailer and index, the record heads and the frames are read at their offsets, so a
//! process whose mappings are all locked holds only what it read. Every record is checked before use. Opening is
//! main-thread work; reading and decoding may run on any thread.
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, Weak};

use samplepack::flac::{self, decode_frame, MAX_BLOCK};
use samplepack::pack::{self, Error, IndexEntry, RecordInfo, FOOTER, MAX_RECORDS, PAGE, PREFIX, TRAILER_ENTRY};

use crate::{hooks, lock};

const FIRST_PAGE: u64 = PAGE as u64;

/// The largest compressed frame read. A record states its own largest frame; the format has no limit, so this follows
/// from its largest block: 4,096 stereo frames take at most about 42 KB, however badly coded. A record with a larger one
/// is refused.
pub const MAX_FRAME_BYTES: usize = 48 * 1024;

/// A pack open read-only.
#[derive(Debug)]
pub struct Pack {
    path: PathBuf,
    file: File,
    /// Committed bytes: a tail the host is still writing is left out.
    len: u64,
    /// Its trailer's entries, sorted by sample id.
    index: Vec<IndexEntry>,
}

/// A sample found in a pack, nothing of it read yet.
#[derive(Clone, Debug)]
pub struct Found {
    pack: Arc<Pack>,
    entry: IndexEntry,
}

/// A sample whose record passed every check.
#[derive(Clone, Debug)]
pub struct Record {
    pack: Arc<Pack>,
    entry: IndexEntry,
    info: RecordInfo,
    /// Where each block starts in the frames, and their end.
    table: Arc<Vec<u32>>,
}

fn read_at(file: &File, offset: u64, out: &mut [u8]) -> io::Result<()> {
    if hooks::FAIL_READS.load(Relaxed) {
        return Err(io::Error::other("reads fail (test hook)"));
    }
    hooks::BYTES_READ.fetch_add(out.len() as u64, Relaxed);
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_exact_at(file, out, offset);
    #[cfg(windows)]
    {
        let (mut out, mut offset) = (out, offset);
        while !out.is_empty() {
            let n = std::os::windows::fs::FileExt::seek_read(file, out, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            offset += n as u64;
            out = &mut out[n..];
        }
        Ok(())
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << 32
}

/// The index of the pack that ends with the trailer at `[trailer, end)`.
fn index_of(file: &File, header: &[u8], trailer: u64, end: u64) -> Result<Vec<IndexEntry>, Error> {
    if end - trailer > (MAX_RECORDS * TRAILER_ENTRY + 2 * PAGE) as u64 {
        return Err(Error::BadFooter); // no trailer is larger
    }
    let mut tail = vec![0; (end - trailer) as usize];
    read_at(file, trailer, &mut tail).map_err(|_| Error::BadFooter)?;
    let tail = pack::Pack::check_tail(header, &tail, usize::try_from(end).map_err(|_| Error::TooLarge)?)?;
    let mut index = vec![IndexEntry::default(); tail.records()];
    tail.index(&mut index)?;
    Ok(index)
}

/// The committed length and index of a pack whose last bytes are not a footer (an append in progress): those of its last
/// trailer that checks, walking the entries from the first page (the format's "Opening and torn tails").
fn recover(file: &File, header: &[u8], size: u64) -> Result<(u64, Vec<IndexEntry>), Error> {
    // nothing committed past the header: an empty pack
    pack::Pack::check_tail(header, &[], PAGE)?;
    let size = size.min(pack::MAX_PACK as u64);
    let mut best = (FIRST_PAGE, Vec::new());
    let mut at = FIRST_PAGE;
    while at + PREFIX as u64 <= size {
        let mut prefix = [0; PREFIX];
        if read_at(file, at, &mut prefix).is_err() {
            break;
        }
        let len = u64_at(&prefix, 8);
        if len < FIRST_PAGE || !len.is_multiple_of(FIRST_PAGE) || len > size - at {
            break;
        }
        if prefix[..4] == pack::MAGIC_TRAILER {
            if let Ok(index) = index_of(file, header, at, at + len) {
                best = (at + len, index);
            }
        }
        at += len;
    }
    Ok(best)
}

fn committed(file: &File, header: &[u8], size: u64) -> Result<(u64, Vec<IndexEntry>), Error> {
    if size < FIRST_PAGE {
        return Err(Error::NotPack);
    }
    if size == FIRST_PAGE {
        return pack::Pack::check_tail(header, &[], PAGE).map(|_| (size, Vec::new()));
    }
    let mut foot = [0; FOOTER];
    let whole = size.is_multiple_of(FIRST_PAGE)
        && read_at(file, size - FOOTER as u64, &mut foot).is_ok()
        && foot[..4] == pack::MAGIC_FOOTER;
    let (trailer, len) = (u64_at(&foot, 8), u64_at(&foot, 16));
    let index = if whole && (FIRST_PAGE..size).contains(&trailer) && len == size - trailer {
        index_of(file, header, trailer, size)
    } else {
        Err(Error::NoFooter)
    };
    match index {
        Err(Error::NoFooter | Error::BadFooter) => recover(file, header, size),
        index => index.map(|index| (size, index)),
    }
}

/// Every pack open in this process.
static PACKS: Mutex<BTreeMap<PathBuf, Weak<Pack>>> = Mutex::new(BTreeMap::new());

impl Pack {
    /// The pack at `path`, or the one this process already holds.
    pub fn open(path: &Path) -> Result<Arc<Self>, String> {
        Self::covering(path, 0)
    }

    /// The pack at `path` with its first `need` bytes: opened again when the host appended past what was committed.
    fn covering(path: &Path, need: u64) -> Result<Arc<Self>, String> {
        let mut packs = lock(&PACKS);
        if let Some(p) = packs.get(path).and_then(Weak::upgrade).filter(|p| p.len >= need) {
            return Ok(p);
        }
        let shown = path.display();
        let file = File::open(path).map_err(|_| format!("cannot open the pack {shown}"))?;
        let size = file
            .metadata()
            .map_err(|_| format!("cannot open the pack {shown}"))?
            .len();
        let mut header = vec![0; PAGE];
        if size >= FIRST_PAGE {
            read_at(&file, 0, &mut header).map_err(|_| format!("cannot read the pack {shown}"))?;
        }
        let (len, index) = committed(&file, &header, size)
            .map_err(|e| format!("not a valid sample pack (error {}): {shown}", e.code()))?;
        let p = Arc::new(Self {
            path: path.to_owned(),
            file,
            len,
            index,
        });
        packs.insert(path.to_owned(), Arc::downgrade(&p));
        Ok(p)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Every sample it holds, by id.
    pub fn samples(self: &Arc<Self>) -> impl Iterator<Item = ([u8; 32], Found)> + '_ {
        self.index.iter().map(|entry| {
            (
                entry.id,
                Found {
                    pack: self.clone(),
                    entry: *entry,
                },
            )
        })
    }

    /// Asks the system to read bytes `[offset, offset + length)` ahead. Called for every span a sound needs, in ascending
    /// order, before anything is read (the format's "Ordering and locality").
    fn will_need(&self, offset: u64, length: u64) {
        let end = offset.saturating_add(length).min(self.len);
        if end > offset {
            read_ahead(&self.file, offset, end - offset);
        }
    }
}

#[cfg(target_vendor = "apple")]
fn read_ahead(file: &File, offset: u64, length: u64) {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct RadVisory {
        offset: i64,
        count: i32,
    }
    const F_RDADVISE: i32 = 44;
    extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    // a pack is at most 1 GiB, so the count fits
    let advice = RadVisory {
        offset: offset as i64,
        count: length.min(1 << 30) as i32,
    };
    // SAFETY: an open file and a struct of the layout the call documents, read during the call
    unsafe { fcntl(file.as_raw_fd(), F_RDADVISE, &advice) };
}

#[cfg(target_os = "linux")]
fn read_ahead(file: &File, offset: u64, length: u64) {
    use std::os::fd::AsRawFd;
    const POSIX_FADV_WILLNEED: i32 = 3;
    extern "C" {
        #[cfg_attr(target_env = "gnu", link_name = "posix_fadvise64")]
        fn posix_fadvise(fd: i32, offset: i64, length: i64, advice: i32) -> i32;
    }
    // SAFETY: an open file and three numbers
    unsafe { posix_fadvise(file.as_raw_fd(), offset as i64, length as i64, POSIX_FADV_WILLNEED) };
}

// shortcut: no read-ahead elsewhere (Windows), not a device platform
#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn read_ahead(_: &File, _: u64, _: u64) {}

impl Found {
    /// Sample `id` at `offset` of the pack at `path`, from the pack's index, or from `length` and `preload` when the
    /// host gave them.
    pub fn at(path: &Path, offset: u64, id: &[u8; 32], length: u64, preload: u64) -> Result<Self, String> {
        // opened again once when the host appended
        for need in [0, offset.saturating_add(length.max(FIRST_PAGE))] {
            let pack = Pack::covering(path, need)?;
            let entry = if length != 0 && preload != 0 {
                Some(IndexEntry {
                    id: *id,
                    offset,
                    length,
                    preload,
                })
                .filter(|e| e.offset.checked_add(e.length).is_some_and(|end| end <= pack.len))
            } else {
                pack::find(&pack.index, id).filter(|e| e.offset == offset).copied()
            };
            if let Some(entry) = entry {
                return Ok(Self { pack, entry });
            }
        }
        Err(format!("no record of that sample at that offset in {}", path.display()))
    }

    /// The one sample of a one-sample pack: what a path reference names.
    pub fn only(path: &Path) -> Result<Self, String> {
        let pack = Pack::open(path)?;
        match pack.index[..] {
            [entry] => Ok(Self { pack, entry }),
            _ => Err(format!("{} is not a one-sample pack", path.display())),
        }
    }

    /// Where it lies, for the order it is read in.
    pub(crate) fn place(&self) -> (&Path, u64) {
        (&self.pack.path, self.entry.offset)
    }

    /// Asks the system to read its header and window ahead.
    pub(crate) fn hint(&self) {
        self.pack.will_need(self.entry.offset, self.entry.preload);
    }

    /// Reads its header and frame table (not its window) and checks them.
    pub fn check(self) -> Result<Record, String> {
        let Self { pack, entry } = self;
        let shown = pack.path.display();
        let end = entry.offset.checked_add(entry.length);
        if entry.preload < FIRST_PAGE || entry.preload > entry.length || end.is_none_or(|end| end > pack.len) {
            return Err(format!(
                "bad sample record (its entry lies outside the pack) in {shown}"
            ));
        }
        let unreadable = |_| format!("cannot read a sample record in {shown}");
        let mut head = vec![0; PAGE];
        read_at(&pack.file, entry.offset, &mut head).map_err(unreadable)?;
        let head_len = u64::from(u32_at(&head, 24)); // a whole number of pages, through the frame table
        if head_len > FIRST_PAGE && head_len <= entry.preload {
            head.resize(head_len as usize, 0);
            read_at(&pack.file, entry.offset + FIRST_PAGE, &mut head[PAGE..]).map_err(unreadable)?;
        }
        let info = pack::Record::check_head(&head, &entry)
            .map_err(|e| format!("bad sample record (error {}) in {shown}", e.code()))?;
        if info.max_frame as usize > MAX_FRAME_BYTES {
            return Err(format!(
                "a sample record in {shown} has a frame larger than the reader takes"
            ));
        }
        let table = head[info.table_offset as usize..]
            .chunks_exact(4)
            .take(info.blocks as usize + 1);
        let table = shared_table(&pack, entry.offset, table.map(|b| u32_at(b, 0)).collect());
        Ok(Record {
            pack,
            entry,
            info,
            table,
        })
    }
}

/// One copy of a record's frame table in the process: the sounds that use the record share it.
fn shared_table(pack: &Pack, offset: u64, table: Vec<u32>) -> Arc<Vec<u32>> {
    type Tables = HashMap<(PathBuf, u64), Weak<Vec<u32>>>;
    static TABLES: Mutex<Option<(Tables, usize)>> = Mutex::new(None);
    let mut tables = lock(&TABLES);
    let (tables, sweep_at) = tables.get_or_insert_with(|| (HashMap::new(), 64));
    if tables.len() >= *sweep_at {
        // not at every record: a prepare would walk every table once for each of its records
        tables.retain(|_, t| t.strong_count() > 0);
        *sweep_at = (2 * tables.len()).max(64);
    }
    let slot = tables.entry((pack.path.clone(), offset)).or_default();
    match slot.upgrade().filter(|held| **held == table) {
        Some(held) => held,
        None => {
            let table = Arc::new(table);
            *slot = Arc::downgrade(&table);
            table
        }
    }
}

/// Working memory for decoding (about 96 KiB): one for each thread that decodes.
pub struct Decoder {
    scratch: flac::Scratch,
    /// The block last decoded, by channel.
    pub channels: [[i16; MAX_BLOCK]; 2],
    bytes: [u8; MAX_FRAME_BYTES],
}

impl Decoder {
    pub fn new() -> Box<Self> {
        Box::new(Self {
            scratch: flac::Scratch::new(),
            channels: [[0; MAX_BLOCK]; 2],
            bytes: [0; MAX_FRAME_BYTES],
        })
    }
}

impl Record {
    pub fn info(&self) -> &RecordInfo {
        &self.info
    }
    pub fn pack(&self) -> &Arc<Pack> {
        &self.pack
    }
    pub(crate) fn each_part(&self, f: &mut dyn FnMut(usize, usize)) {
        f(Arc::as_ptr(&self.pack) as usize, size_of_val(&self.pack.index[..]));
        f(Arc::as_ptr(&self.table) as usize, size_of_val(&self.table[..]));
    }
    pub(crate) fn id(&self) -> &[u8; 32] {
        &self.entry.id
    }
    /// Its place among the process's records: packs are never rewritten.
    pub(crate) fn place(&self) -> (&Path, u64) {
        (&self.pack.path, self.entry.offset)
    }
    fn window_at(&self) -> u64 {
        self.entry.offset + u64::from(self.info.head_len)
    }
    fn frames_at(&self) -> u64 {
        self.window_at() + u64::from(self.info.window_bytes)
    }

    /// Decodes block `block` into `d.channels` and returns its frames: 0 when it does not decode (it plays as silence),
    /// an error when it cannot be read.
    pub fn decode_block(&self, block: u32, d: &mut Decoder) -> io::Result<usize> {
        if block >= self.info.blocks {
            return Ok(0);
        }
        let (a, b) = (self.table[block as usize], self.table[block as usize + 1]);
        let Some(bytes) = d.bytes.get_mut(..b.saturating_sub(a) as usize) else {
            return Ok(0);
        };
        read_at(&self.pack.file, self.frames_at() + u64::from(a), bytes)?;
        let [left, right] = &mut d.channels;
        let right = if self.info.channels == 2 {
            &mut right[..]
        } else {
            &mut []
        };
        let want = self.info.block_frames(block);
        Ok(match decode_frame(bytes, 0, &mut d.scratch, left, right) {
            Ok(f) if f.channels == self.info.channels && f.samples == want && f.consumed as usize == bytes.len() => {
                want as usize
            }
            _ => 0,
        })
    }

    /// Frames from `from` on, interleaved, into `out` (whole frames), from the window when they lie in it.
    pub fn read(&self, from: u32, out: &mut [i16], d: &mut Decoder) -> io::Result<()> {
        let c = self.info.channels as usize;
        let count = out.len() / c;
        if count == 0 {
            return Ok(());
        }
        let from_u64 = u64::from(from);
        let end_u64 = from_u64.saturating_add(count as u64);
        if end_u64 <= u64::from(self.info.window_frames) {
            let samples = count * c;
            let mut bytes = vec![0; samples * 2];
            read_at(&self.pack.file, self.window_at() + from_u64 * c as u64 * 2, &mut bytes)?;
            for (x, b) in out[..samples].iter_mut().zip(bytes.chunks_exact(2)) {
                *x = i16::from_le_bytes([b[0], b[1]]);
            }
            return Ok(());
        }
        let size = u64::from(self.info.block_size);
        let mut f = from_u64;
        while f < end_u64 {
            let (block, at) = (f / size, (f % size) as usize);
            let got = match u32::try_from(block) {
                Ok(b) => self.decode_block(b, d)?,
                Err(_) => 0,
            };
            let n = (end_u64 - f).min(size - at as u64) as usize;
            let to = &mut out[(f - from_u64) as usize * c..][..n * c];
            for (k, frame) in to.chunks_exact_mut(c).enumerate() {
                for (x, ch) in frame.iter_mut().zip(&d.channels) {
                    *x = if at + k < got { ch[at + k] } else { 0 };
                }
            }
            f += n as u64;
        }
        Ok(())
    }

    /// Asks the system to read ahead what frames `[from, from + count)` are decoded from, unless the window has them.
    pub(crate) fn hint(&self, from: u32, count: u32) {
        let end = u64::from(from) + u64::from(count);
        if end <= u64::from(self.info.window_frames) {
            return;
        }
        let last = self.table.len() - 1;
        let block = |f: u64| self.table[usize::try_from(f).unwrap_or(last).min(last)];
        let size = u64::from(self.info.block_size);
        let (a, b) = (block(u64::from(from) / size), block(end.div_ceil(size)));
        self.pack
            .will_need(self.frames_at() + u64::from(a), u64::from(b.saturating_sub(a)));
    }
}
