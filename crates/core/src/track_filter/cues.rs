//! Thinner served Cues: variants of the trim, chosen by a [`CuesVariant`].
//!
//! A player waits before it starts in proportion to the Cues it is served, and the trim
//! still serves a cue point for every video keyframe. Each variant first removes subtitle
//! cue positions as the trim does (a point left with no position is removed), then:
//!
//! - [`Keep`] chooses which of the points left are served, by time, among the points that
//!   hold a position of a video track. Kept points keep their order and their `CueTime`,
//!   `CueTrack` and `CueClusterPosition` bytes.
//! - `lean` drops exactly `CueRelativePosition`, `CueDuration` and `CueBlockNumber` from
//!   each kept `CueTrackPositions`.
//! - [`Keep::None`] serves no Cues at all: the Cues element, every `Seek` entry that
//!   points at it and the `CRC-32` of each `SeekHead` holding one become Voids of the same
//!   length.
//!
//! Every variant is made of same-length overwrites, stored as a [`Mode::Trim`] patch in the
//! trim's format, so serving it is the trim's code.

use std::borrow::Cow;
use std::fmt;

use super::{
    CuesLayout, Edit, Mode, NoPatch, Patch, corrupt, cues_edit, subtitle_numbers, trim, trim_point,
    unique_track_numbers, void,
};
use crate::ByteRange;
use crate::mkv::{CUES, CuePoint, Cues, Mkv, TrackKind};

/// The bytes one served cue point costs at start, as bytes a seek reads forward: one cue
/// point's start cost (1.35 ms) times the warm LAN throughput (58.75 MB/s).
// ponytail: one set of measurements, entry 10's server-side finding (epic instant-start's
// Notes, 2026-12-08), on one player and one LAN. Upgrade path: make it a setting once
// entry 15 measures more titles.
pub const BUDGET_BYTES_PER_POINT: u64 = 79_312;

const NO_SCALE: &str = "the file's TimestampScale could not be read";
const NO_SPAN: &str = "the Cues span no time";
const SECOND_CUES: &str = "a SeekHead names a second Cues element";
const NOTHING_LEFT: &str = "no cue point would be left";

/// Which Cues a [`Mode::Trim`] patch serves. The default is the trim.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CuesVariant {
    pub keep: Keep,
    /// Each kept `CueTrackPositions` loses `CueRelativePosition`, `CueDuration` and
    /// `CueBlockNumber`. Ignored with [`Keep::None`].
    pub lean: bool,
}

/// Which cue points are served, after the subtitle positions are removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Keep {
    /// Every point: the trim.
    #[default]
    All,
    /// Among the points that hold a video position: the first, then the first at or after
    /// each multiple of `every_ms`.
    Every { every_ms: u64 },
    /// Among the points that hold a video position: every one before `dense_ms`, then as
    /// [`Keep::Every`].
    DenseStart { dense_ms: u64, every_ms: u64 },
    /// As [`Keep::Every`], spaced by [`budget_every_ms`] of the span from the first to the
    /// last of those points and the file size, at most `max_ms`.
    Budget { max_ms: u64 },
    /// No Cues at all.
    None,
}

impl CuesVariant {
    /// Whether this is the trim, worked out by today's code.
    #[must_use]
    pub fn is_trim(&self) -> bool {
        *self == Self::default()
    }

    /// Whether it picks points by time, so needs the file's `TimestampScale`.
    #[must_use]
    pub const fn needs_time(&self) -> bool {
        matches!(
            self.keep,
            Keep::Every { .. } | Keep::DenseStart { .. } | Keep::Budget { .. }
        )
    }
}

/// Short and without spaces, for logs: `trim`, `every(10000ms)+lean`, `none`.
impl fmt::Display for CuesVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.keep {
            Keep::All => f.write_str("trim")?,
            Keep::Every { every_ms } => write!(f, "every({every_ms}ms)")?,
            Keep::DenseStart { dense_ms, every_ms } => {
                write!(f, "dense-start({dense_ms}ms,{every_ms}ms)")?;
            }
            Keep::Budget { max_ms } => write!(f, "budget(max:{max_ms}ms)")?,
            Keep::None => return f.write_str("none"),
        }
        if self.lean {
            f.write_str("+lean")?;
        }
        Ok(())
    }
}

/// The point spacing in ms that minimises start plus the worst read forward on a skip, for
/// Cues spanning `span_ms` in a file of `file_size` bytes, at most `max_ms`. Start grows as
/// `c·D/N` and the read forward as `N·R/T` (`R` the bitrate, `T` the throughput), so
/// `N² = D² · c·T / S` with `c·T` = [`BUDGET_BYTES_PER_POINT`]. `None` when the span or
/// the size is 0.
#[must_use]
pub fn budget_every_ms(span_ms: u64, file_size: u64, max_ms: u64) -> Option<u64> {
    if span_ms == 0 || file_size == 0 {
        return None;
    }
    let squared = u128::from(span_ms)
        .saturating_mul(u128::from(span_ms))
        .saturating_mul(u128::from(BUDGET_BYTES_PER_POINT))
        / u128::from(file_size);
    let every = u64::try_from(squared.isqrt()).unwrap_or(u64::MAX);
    Some(every.min(max_ms))
}

/// Works out the [`Mode::Trim`] patch that serves `variant`'s Cues for a file of
/// `file_size` bytes. `timestamp_scale` is the file's, in ns, `None` when it could not be
/// read; only variants that pick points by time need it.
///
/// The default variant returns the trim's patch, or its refusal. Every other variant
/// refuses as the trim does a file with no Cues or two `TrackEntries` with one number, but
/// not one whose Cues name no subtitle track. It refuses with [`NoPatch::Variant`] when it
/// cannot apply (no `TimestampScale`, Cues that span no time for [`Keep::Budget`], no cue
/// point left to serve, a second Cues element for [`Keep::None`]), and with
/// [`NoPatch::CuesUnchanged`] when it would serve the Cues as they are.
pub fn work_out_cues(
    mkv: &Mkv,
    variant: &CuesVariant,
    file_size: u64,
    timestamp_scale: Option<u64>,
) -> Result<Patch, NoPatch> {
    if variant.is_trim() {
        return trim(mkv);
    }
    let cues = mkv.cues.as_ref().ok_or(NoPatch::NoCues)?;
    unique_track_numbers(mkv)?;
    if variant.keep == Keep::None {
        return no_cues(mkv, cues);
    }
    let subtitles = subtitle_numbers(mkv);
    let video: Vec<u64> = mkv
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Video)
        .map(|t| t.number)
        .collect();
    // The time keeps choose among, and serve, only points a video track is cued in.
    let candidate = |p: &CuePoint| match variant.keep {
        Keep::All => p.positions.iter().any(|q| !subtitles.contains(&q.track)),
        _ => p.positions.iter().any(|q| video.contains(&q.track)),
    };
    let left: Vec<&CuePoint> = cues.points.iter().filter(|p| candidate(p)).collect();
    if left.is_empty() {
        // An empty Cues element is not Matroska: a Cues holds at least one CuePoint.
        return Err(NoPatch::Variant(NOTHING_LEFT));
    }
    let served = select(&left, variant.keep, file_size, timestamp_scale)?;

    let layout = CuesLayout::of(cues)?;
    let mut kept: Vec<Cow<'_, [u8]>> = Vec::with_capacity(served.len());
    for point in served {
        let bytes = layout.point_bytes(cues, point)?;
        let names_subtitle = point.positions.iter().any(|q| subtitles.contains(&q.track));
        if !variant.lean && !names_subtitle {
            kept.push(Cow::Borrowed(bytes));
            continue;
        }
        // Never `None`: every point left names a track that is not a subtitle.
        let rewritten = trim_point(bytes, point, &subtitles, variant.lean)
            .map_err(|reason| corrupt(point.range.start, reason))?
            .ok_or_else(|| corrupt(point.range.start, "a kept CuePoint left with no position"))?;
        kept.push(Cow::Owned(rewritten));
    }
    let edit = cues_edit(cues, &layout, &kept)?.ok_or(NoPatch::CuesUnchanged)?;
    Ok(trim_patch(vec![edit]))
}

fn trim_patch(edits: Vec<Edit>) -> Patch {
    Patch {
        mode: Mode::Trim,
        hidden: Vec::new(),
        edits,
        blocks: Vec::new(),
    }
}

/// The points `keep` serves, in order, from `points`, the points left after the trim.
fn select<'a>(
    points: &[&'a CuePoint],
    keep: Keep,
    file_size: u64,
    timestamp_scale: Option<u64>,
) -> Result<Vec<&'a CuePoint>, NoPatch> {
    let (dense_ms, every_ms) = match keep {
        Keep::All => return Ok(points.to_vec()),
        Keep::None => return Ok(Vec::new()),
        Keep::Every { every_ms } => (0, every_ms),
        Keep::DenseStart { dense_ms, every_ms } => (dense_ms, every_ms),
        Keep::Budget { max_ms } => {
            let scale = timestamp_scale.ok_or(NoPatch::Variant(NO_SCALE))?;
            let first = points.iter().map(|p| p.time).min().unwrap_or_default();
            let last = points.iter().map(|p| p.time).max().unwrap_or_default();
            let span = ms(last, scale).saturating_sub(ms(first, scale));
            let every =
                budget_every_ms(span, file_size, max_ms).ok_or(NoPatch::Variant(NO_SPAN))?;
            (0, every)
        }
    };
    let scale = timestamp_scale.ok_or(NoPatch::Variant(NO_SCALE))?;
    let every = ticks(every_ms, scale).max(1);
    let dense = if dense_ms == 0 {
        0
    } else {
        ticks(dense_ms, scale).max(1)
    };
    let mut next = 0u64;
    let mut served = Vec::new();
    for &point in points {
        if point.time < dense || point.time >= next {
            served.push(point);
            next = (point.time / every).saturating_add(1).saturating_mul(every);
        }
    }
    Ok(served)
}

/// `ms` in Cues ticks of `scale` ns, rounded down.
fn ticks(ms: u64, scale: u64) -> u64 {
    let ticks = u128::from(ms) * 1_000_000 / u128::from(scale.max(1));
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// `ticks` of `scale` ns in ms, rounded down.
fn ms(ticks: u64, scale: u64) -> u64 {
    let ms = u128::from(ticks) * u128::from(scale) / 1_000_000;
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// The [`Keep::None`] patch: Voids over the Cues element, over every `Seek` entry that
/// points at it, and once over the `CRC-32` of each `SeekHead` holding such an entry, which
/// the change would make wrong. A `Seek` that names another Cues element is refused, since a
/// reader would follow it once the first is gone.
fn no_cues(mkv: &Mkv, cues: &Cues) -> Result<Patch, NoPatch> {
    let element = cues.element;
    let mut ranges = vec![element];
    let mut crcs: Vec<ByteRange> = Vec::new();
    for seek in mkv.seeks.iter().filter(|seek| seek.id == CUES) {
        if seek.target != element.start {
            return Err(NoPatch::Variant(SECOND_CUES));
        }
        ranges.push(seek.element);
        if let Some(crc) = seek.crc
            && !crcs.contains(&crc)
        {
            crcs.push(crc);
        }
    }
    ranges.extend(crcs);
    let mut edits = Vec::with_capacity(ranges.len());
    for range in ranges {
        let bytes = void(range.len())
            .ok_or_else(|| corrupt(range.start, "an element too short to void"))?;
        edits.push(Edit {
            at: range.start,
            bytes,
        });
    }
    edits.sort_by_key(|e| e.at);
    for pair in edits.windows(2) {
        if let [before, after] = pair
            && before.range().end > after.at
        {
            return Err(corrupt(after.at, "two voided elements overlap"));
        }
    }
    Ok(trim_patch(edits))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_spacing() {
        assert_eq!(budget_every_ms(0, 1000, 15_000), None);
        assert_eq!(budget_every_ms(1000, 0, 15_000), None);
        // 2 h of a 60 GB file: about 8.3 s.
        let every = budget_every_ms(7_200_000, 60_000_000_000, 15_000).unwrap();
        assert_eq!(every, 8278);
        assert_eq!(budget_every_ms(7_200_000, 1_000_000, 15_000), Some(15_000));
        assert_eq!(budget_every_ms(u64::MAX, 1, u64::MAX), Some(u64::MAX));
    }

    #[test]
    fn display_has_no_spaces() {
        let shown = |keep, lean| CuesVariant { keep, lean }.to_string();
        assert_eq!(shown(Keep::All, false), "trim");
        assert_eq!(shown(Keep::All, true), "trim+lean");
        assert_eq!(
            shown(Keep::Every { every_ms: 10_000 }, true),
            "every(10000ms)+lean"
        );
        assert_eq!(
            shown(
                Keep::DenseStart {
                    dense_ms: 600_000,
                    every_ms: 10_000
                },
                false
            ),
            "dense-start(600000ms,10000ms)"
        );
        assert_eq!(
            shown(Keep::Budget { max_ms: 15_000 }, false),
            "budget(max:15000ms)"
        );
        assert_eq!(shown(Keep::None, true), "none");
    }

    #[test]
    fn ticks_round_down_and_back() {
        assert_eq!(ticks(10_000, 1_000_000), 10_000);
        assert_eq!(ticks(1, 1_000_000_000), 0);
        assert_eq!(ms(10_000, 1_000_000), 10_000);
        assert_eq!(ms(3, 100_000), 0);
    }
}
