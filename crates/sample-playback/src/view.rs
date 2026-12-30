// SPDX-License-Identifier: AGPL-3.0-or-later
//! A region's audio, as the caller holds it: 16-bit PCM, interleaved when stereo, frames counted from the region's start.
use alloc::{sync::Arc, vec, vec::Vec};
use core::fmt;

use crate::stream::Source;

/// Zero frames before a region's first frame, and after its last when it is in memory whole.
pub const GUARD_PRE: u32 = 32;
pub const GUARD_POST: u32 = 1024;
/// Values every buffer holds past its last frame (the conversion to float reads four at a time).
pub const OVERREAD: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewError {
    /// No audio, a rate that is not positive, or neither one nor two channels.
    Empty,
    /// A buffer is shorter than its frames and guards.
    Short,
    /// The loop lies outside the region's frames.
    Loop,
    /// Frames from here on are neither in memory nor streamed.
    Missing(u32),
}

impl fmt::Display for ViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("missing or empty"),
            Self::Short => f.write_str("a buffer shorter than its frames"),
            Self::Loop => f.write_str("the loop lies outside its frames"),
            Self::Missing(at) => write!(f, "frames from {at} on are neither loaded nor streamed"),
        }
    }
}

impl core::error::Error for ViewError {}

/// A forward loop's frames, the end exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loop {
    pub start: u32,
    pub end: u32,
}

/// What a region plays: its first `head` frames in memory, then either the rest of them too, or a stream. The body of a
/// forward loop past the head is kept in memory whole, or streams with the rest. The constructors check every buffer's
/// length, so a reader never leaves them.
#[derive(Clone)]
pub struct SampleView {
    pub(crate) data: Arc<Vec<i16>>,
    pub(crate) body: Option<Arc<Vec<i16>>>,
    pub(crate) stream: Option<Source>,
    pub(crate) frames: u32,
    pub(crate) head: u32,
    pub(crate) channels: u8,
    pub(crate) rate: f32,
    pub(crate) looped: Option<Loop>,
}

impl SampleView {
    /// `data`: [`GUARD_PRE`] zero frames, the region's first `head` frames, then [`GUARD_POST`] zero frames when `head` is
    /// all `frames` of them, else [`OVERREAD`] frames of any value.
    pub fn new(data: Arc<Vec<i16>>, frames: u32, head: u32, channels: u8, rate: f32) -> Result<Self, ViewError> {
        if frames == 0 || !(1..=2).contains(&channels) || !rate.is_finite() || rate <= 0.0 {
            return Err(ViewError::Empty);
        }
        let head = head.min(frames);
        let post = if head == frames { GUARD_POST } else { OVERREAD };
        let need = (u64::from(GUARD_PRE) + u64::from(head) + u64::from(post)) * u64::from(channels);
        if (data.len() as u64) < need {
            return Err(ViewError::Short);
        }
        Ok(Self {
            data,
            body: None,
            stream: None,
            frames,
            head,
            channels,
            rate,
            looped: None,
        })
    }

    /// A copy of a region's frames, interleaved, in memory whole.
    pub fn whole(pcm: &[i16], channels: u8, rate: f32) -> Result<Self, ViewError> {
        if !(1..=2).contains(&channels) || !rate.is_finite() || rate <= 0.0 {
            return Err(ViewError::Empty);
        }
        let c = usize::from(channels);
        let frames = pcm.len() / c;
        let frames_u32 = u32::try_from(frames).map_err(|_| ViewError::Short)?;
        if frames_u32 == 0 {
            return Err(ViewError::Empty);
        }
        let total = (GUARD_PRE as usize)
            .checked_add(frames)
            .and_then(|n| n.checked_add(GUARD_POST as usize))
            .and_then(|n| n.checked_mul(c))
            .ok_or(ViewError::Short)?;
        let mut data = vec![0; total];
        data[GUARD_PRE as usize * c..][..frames * c].copy_from_slice(&pcm[..frames * c]);
        Self::new(Arc::new(data), frames_u32, frames_u32, channels, rate)
    }

    /// The frames from the head on (up to the loop's body, when that is in memory) come from `source`.
    pub fn with_stream(mut self, source: Source) -> Self {
        self.stream = Some(source);
        self
    }

    /// Plays a forward loop. `body`: the loop's frames then [`OVERREAD`] values, for a loop past the head kept in memory.
    pub fn with_loop(mut self, l: Loop, body: Option<Arc<Vec<i16>>>) -> Result<Self, ViewError> {
        if l.end > self.frames || l.start >= l.end {
            return Err(ViewError::Loop);
        }
        if let Some(b) = &body {
            let need = u64::from(l.end - l.start) * u64::from(self.channels) + u64::from(OVERREAD);
            if (b.len() as u64) < need {
                return Err(ViewError::Short);
            }
        }
        self.looped = Some(l);
        self.body = body;
        Ok(self)
    }

    /// Whether every frame the region plays is in memory or streamed.
    pub fn check(&self) -> Result<(), ViewError> {
        let resident = self.head == self.frames || self.kept_loop().is_some_and(|l| l.start <= self.head);
        if resident || self.stream.is_some() {
            Ok(())
        } else {
            Err(ViewError::Missing(self.head))
        }
    }

    pub fn frames(&self) -> u32 {
        self.frames
    }
    pub fn head(&self) -> u32 {
        self.head
    }

    /// Reads one resident sample in `[-1, 1]` from the in-memory head (or `None` if past `head`).
    #[inline]
    pub fn sample_f32(&self, channel: usize, frame: usize) -> Option<f32> {
        let c = usize::from(self.channels);
        if frame >= self.head as usize || channel >= c {
            return None;
        }
        let idx = (GUARD_PRE as usize + frame) * c + channel;
        self.data.get(idx).map(|&s| f32::from(s) * (1.0 / 32768.0))
    }
    pub fn channels(&self) -> u8 {
        self.channels
    }
    pub fn rate(&self) -> f32 {
        self.rate
    }
    pub fn looped(&self) -> Option<Loop> {
        self.looped
    }
    pub fn streams(&self) -> bool {
        self.stream.is_some()
    }

    /// The buffers it holds in memory: the head, and a loop's body.
    pub fn buffers(&self) -> impl Iterator<Item = &Arc<Vec<i16>>> {
        core::iter::once(&self.data).chain(&self.body)
    }

    /// The loop, when its whole body is in memory.
    pub(crate) fn kept_loop(&self) -> Option<Loop> {
        self.looped.filter(|l| l.end <= self.head || self.body.is_some())
    }

    /// Where frame 0 is.
    pub(crate) fn first(&self) -> *const i16 {
        self.data
            .as_ptr()
            .wrapping_add(GUARD_PRE as usize * usize::from(self.channels))
    }
}
