//! Hides surplus subtitle tracks of a Matroska file without moving a byte.
//!
//! [`work_out`] takes what [`mkv::Reader`] read from a file's head, Tags and Cues and
//! decides which subtitle tracks to hide. It returns a [`Patch`]: edits of the same length
//! as the bytes they replace (each hidden `TrackEntry` becomes a Void, and the Cues lose the
//! points of hidden tracks), and the position of every block of a hidden track, whose
//! one-byte element ID becomes a Void ID. A cue point that names any hidden track is dropped
//! whole, so a kept track's position in the same point (a video keyframe cued at the same
//! time) goes with it. The file size and every offset stay the same, so
//! byte ranges of the patched file line up with the original. When a patch cannot be made
//! safely, it returns the reason as a [`NoPatch`]. It does no I/O.

use std::collections::BTreeSet;

use crate::ByteRange;
use crate::mkv::{self, Cues, Mkv, Track, TrackKind};

/// Files with at most this many subtitle tracks are left alone.
pub const SUBTITLE_THRESHOLD: usize = 8;
/// Bytes from the start of a block that [`HiddenBlock::is_block`] looks at.
pub const BLOCK_PROBE: usize = 64;
/// Bytes from the start of a Cluster that hold its whole header: a 4-byte ID and a size of
/// at most 8 bytes.
pub const CLUSTER_PROBE: usize = 12;

const CUES_ID: [u8; 4] = [0x1C, 0x53, 0xBB, 0x6B];
const CLUSTER: u32 = 0x1F43_B675;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const VOID: u8 = 0xEC;

/// How to hide the surplus subtitle tracks of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    /// Track numbers of the hidden tracks, in track order.
    pub hidden: Vec<u64>,
    /// Same-length overwrites, in file order, never overlapping.
    pub edits: Vec<Edit>,
    /// Every block of a hidden track, distinct, in file order.
    pub blocks: Vec<HiddenBlock>,
}

/// Overwrite the file bytes from `at` with `bytes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub at: u64,
    pub bytes: Vec<u8>,
}

impl Edit {
    /// The bytes this edit replaces.
    #[must_use]
    pub fn range(&self) -> ByteRange {
        ByteRange {
            start: self.at,
            end: self.at.saturating_add(self.bytes.len() as u64),
        }
    }
}

/// One block of a hidden track, where the Cues say it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiddenBlock {
    pub track: u64,
    /// Absolute offset of the Cluster that holds the block.
    pub cluster_at: u64,
    /// The block's offset from the start of the Cluster's data.
    pub relative: u64,
}

/// Why a file gets no patch.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoPatch {
    #[error("not a Matroska file: {0}")]
    NotMatroska(&'static str),
    #[error("the Matroska head or Cues could not be read: {0}")]
    Unreadable(mkv::Error),
    #[error(
        "{subtitles} subtitle tracks; tracks are hidden only above {}",
        SUBTITLE_THRESHOLD
    )]
    FewSubtitles { subtitles: usize },
    #[error("every subtitle track is kept")]
    NothingHidden,
    #[error("the file has no Cues, so the blocks of hidden tracks cannot be found")]
    NoCues,
    #[error("track {track} has no NUMBER_OF_FRAMES tag, so its blocks cannot be counted")]
    NoFrameCount { track: u64 },
    #[error("the Cues locate {cues} blocks of track {track} but it has {frames} frames")]
    CueCountDiffers {
        track: u64,
        cues: usize,
        frames: u64,
    },
    #[error("a cue of track {track} has no CueRelativePosition, so its block cannot be found")]
    NoBlockPosition { track: u64 },
    #[error("the rewritten Cues would leave a 1-byte gap, which no Void can fill")]
    CuesGap,
}

const fn corrupt(offset: u64, reason: &'static str) -> NoPatch {
    NoPatch::Unreadable(mkv::Error::Corrupt { offset, reason })
}

/// Works out the patch for the file `read` describes.
///
/// The rule: only a file with more than [`SUBTITLE_THRESHOLD`] subtitle tracks is
/// patched. It keeps the first English non-forced subtitle track and every English forced
/// one, and hides every other subtitle track. Video, audio and other tracks are never
/// hidden. A track is English when its language starts with `en`, in any case. A file with
/// no English subtitle track has every subtitle track hidden.
///
/// Every block of a hidden track must be located: the track needs a `NUMBER_OF_FRAMES`
/// tag, every cue of the track a `CueRelativePosition`, and the distinct cued positions
/// must number exactly its frames.
pub fn work_out(read: Result<Mkv, mkv::Error>) -> Result<Patch, NoPatch> {
    let mkv = read.map_err(|error| match error {
        mkv::Error::NotMatroska(why) => NoPatch::NotMatroska(why),
        other => NoPatch::Unreadable(other),
    })?;
    let subtitles: Vec<&Track> = mkv
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .collect();
    if subtitles.len() <= SUBTITLE_THRESHOLD {
        return Err(NoPatch::FewSubtitles {
            subtitles: subtitles.len(),
        });
    }
    let hidden = hidden_tracks(&subtitles);
    if hidden.is_empty() {
        return Err(NoPatch::NothingHidden);
    }
    let cues = mkv.cues.as_ref().ok_or(NoPatch::NoCues)?;
    let mut numbers = BTreeSet::new();
    for track in &mkv.tracks {
        if !numbers.insert(track.number) {
            return Err(corrupt(
                track.entry.start,
                "two TrackEntries share a TrackNumber",
            ));
        }
    }

    let mut blocks = Vec::new();
    for track in &hidden {
        blocks.extend(located_blocks(&mkv, cues, track)?);
    }
    blocks.sort_by_key(|b| (b.cluster_at, b.relative, b.track));
    blocks.dedup();

    let hidden_numbers: BTreeSet<u64> = hidden.iter().map(|t| t.number).collect();
    let mut edits = Vec::new();
    for track in &hidden {
        let bytes = void(track.entry.len())
            .ok_or_else(|| corrupt(track.entry.start, "a TrackEntry too short to void"))?;
        edits.push(Edit {
            at: track.entry.start,
            bytes,
        });
    }
    if let Some(edit) = rewrite_cues(cues, &hidden_numbers)? {
        edits.push(edit);
    }
    edits.sort_by_key(|e| e.at);
    for pair in edits.windows(2) {
        if let [before, after] = pair
            && before.range().end > after.at
        {
            return Err(corrupt(after.at, "a hidden TrackEntry overlaps the Cues"));
        }
    }
    Ok(Patch {
        hidden: hidden.iter().map(|t| t.number).collect(),
        edits,
        blocks,
    })
}

/// The subtitle tracks to hide, in track order.
fn hidden_tracks<'a>(subtitles: &[&'a Track]) -> Vec<&'a Track> {
    let english = |t: &Track| t.language.to_ascii_lowercase().starts_with("en");
    let keep = subtitles.iter().position(|t| english(t) && !t.forced);
    subtitles
        .iter()
        .enumerate()
        .filter(|&(i, t)| Some(i) != keep && !(english(t) && t.forced))
        .map(|(_, t)| *t)
        .collect()
}

/// Every block of `track`, from its cues, once they are known to cover all its frames.
fn located_blocks(mkv: &Mkv, cues: &Cues, track: &Track) -> Result<Vec<HiddenBlock>, NoPatch> {
    let number = track.number;
    let frames = track
        .uid
        .and_then(|uid| mkv.frames.get(&uid))
        .copied()
        .ok_or(NoPatch::NoFrameCount { track: number })?;
    let mut positions = BTreeSet::new();
    for position in cues
        .points
        .iter()
        .flat_map(|point| &point.positions)
        .filter(|position| position.track == number)
    {
        let relative = position
            .relative
            .ok_or(NoPatch::NoBlockPosition { track: number })?;
        positions.insert((position.cluster_at, relative));
    }
    if positions.len() as u64 != frames {
        return Err(NoPatch::CueCountDiffers {
            track: number,
            cues: positions.len(),
            frames,
        });
    }
    Ok(positions
        .into_iter()
        .map(|(cluster_at, relative)| HiddenBlock {
            track: number,
            cluster_at,
            relative,
        })
        .collect())
}

/// The Cues element with only the cue points that name no hidden track: the Cues ID, a
/// size field of the old one's length, the kept points' bytes in order, then one Void to
/// the old length. `None` when nothing is dropped. A point that names any hidden track is
/// dropped whole, with the positions of kept tracks it also holds.
// ponytail: two copies of the Cues sit in memory, each up to the reader's 64 MB body cap:
// the reader's `Cues.body` and this edit's rewritten Cues. Upgrade path: the reader keeps
// only the kept points' ranges and the edit is described as those ranges plus a Void
// header, both read from the file when the patch is applied.
fn rewrite_cues(cues: &Cues, hidden: &BTreeSet<u64>) -> Result<Option<Edit>, NoPatch> {
    let element = cues.element;
    let bad = |reason| corrupt(element.start, reason);
    let body_at = element
        .end
        .checked_sub(cues.body.len() as u64)
        .ok_or_else(|| bad("Cues body longer than the element"))?;
    let size_len = body_at
        .checked_sub(element.start)
        .and_then(|header| header.checked_sub(CUES_ID.len() as u64))
        .and_then(|len| usize::try_from(len).ok())
        .filter(|len| (1..=8).contains(len))
        .ok_or_else(|| bad("Cues header of an impossible length"))?;

    let mut body = Vec::new();
    for point in &cues.points {
        if point.positions.iter().any(|p| hidden.contains(&p.track)) {
            continue;
        }
        let bytes = point
            .range
            .start
            .checked_sub(body_at)
            .zip(point.range.end.checked_sub(body_at))
            .and_then(|(start, end)| {
                let start = usize::try_from(start).ok()?;
                let end = usize::try_from(end).ok()?;
                cues.body.get(start..end)
            })
            .ok_or_else(|| bad("CuePoint outside the Cues body"))?;
        body.extend_from_slice(bytes);
    }
    let gap = cues
        .body
        .len()
        .checked_sub(body.len())
        .ok_or_else(|| bad("CuePoints overlap"))?;
    match gap {
        0 => return Ok(None),
        1 => return Err(NoPatch::CuesGap),
        _ => {}
    }

    // Shorter than the old body, so it fits the old size field when that body did.
    let marker = 1u64 << (7 * size_len);
    if cues.body.len() as u64 > marker - 2 {
        return Err(bad("Cues body too long for its size field"));
    }
    let size = (body.len() as u64 | marker).to_be_bytes();
    let size = size
        .get(8 - size_len..)
        .ok_or_else(|| bad("Cues header of an impossible length"))?;
    let mut bytes = Vec::with_capacity(cues.body.len().saturating_add(4 + size_len));
    bytes.extend_from_slice(&CUES_ID);
    bytes.extend_from_slice(size);
    bytes.extend_from_slice(&body);
    bytes.extend(void(gap as u64).ok_or(NoPatch::CuesGap)?);
    if bytes.len() as u64 != element.len() {
        return Err(bad("Cues rewrite changed its length"));
    }
    Ok(Some(Edit {
        at: element.start,
        bytes,
    }))
}

/// A Void element exactly `total` bytes long: the smallest size field that fits, then
/// zeros. `None` below 2 bytes or past the largest 8-byte size.
fn void(total: u64) -> Option<Vec<u8>> {
    for size_len in 1..=8u32 {
        let Some(payload) = total.checked_sub(1 + u64::from(size_len)) else {
            continue;
        };
        let marker = 1u64 << (7 * size_len);
        // All ones is "unknown size", so the largest payload is two below the marker.
        if payload > marker - 2 {
            continue;
        }
        let mut out = Vec::with_capacity(usize::try_from(total).ok()?);
        out.push(VOID);
        let size = (payload | marker).to_be_bytes();
        out.extend_from_slice(size.get(8 - size_len as usize..)?);
        out.resize(usize::try_from(total).ok()?, 0);
        return Some(out);
    }
    None
}

impl Patch {
    /// Applies the edits to `buf`, which holds file bytes from `at`: any window of the file.
    pub fn apply_edits(&self, at: u64, buf: &mut [u8]) {
        let end = at.saturating_add(buf.len() as u64);
        for edit in &self.edits {
            let range = edit.range();
            let (from, to) = (range.start.max(at), range.end.min(end));
            if from >= to {
                continue;
            }
            let window = |offset: u64| -> Option<std::ops::Range<usize>> {
                let start = usize::try_from(offset).ok()?;
                Some(start..start.checked_add(usize::try_from(to - from).ok()?)?)
            };
            let (Some(src), Some(dst)) = (window(from - range.start), window(from - at)) else {
                continue;
            };
            if let (Some(src), Some(dst)) = (edit.bytes.get(src), buf.get_mut(dst)) {
                dst.copy_from_slice(src);
            }
        }
    }

    /// Patches a whole file in memory: the edits, then each listed block whose bytes are
    /// a block of its track gets the Void ID. A block that is not where the Cues say is
    /// left alone.
    pub fn apply(&self, file: &mut [u8]) {
        self.apply_edits(0, file);
        for block in &self.blocks {
            let Some(at) = probe(file, block.cluster_at, CLUSTER_PROBE)
                .and_then(|header| block.block_at(header))
            else {
                continue;
            };
            if !probe(file, at, BLOCK_PROBE).is_some_and(|bytes| block.is_block(bytes)) {
                continue;
            }
            if let Some(id) = usize::try_from(at).ok().and_then(|at| file.get_mut(at)) {
                *id = VOID;
            }
        }
    }
}

/// Up to `len` bytes of `file` from `at`.
fn probe(file: &[u8], at: u64, len: usize) -> Option<&[u8]> {
    let rest = file.get(usize::try_from(at).ok()?..)?;
    Some(rest.get(..len).unwrap_or(rest))
}

impl HiddenBlock {
    /// The block's absolute offset, from the first bytes of its Cluster (up to
    /// [`CLUSTER_PROBE`]). `None` unless they start a Cluster header.
    #[must_use]
    pub fn block_at(&self, cluster_header: &[u8]) -> Option<u64> {
        let (id, id_len) = element_id(cluster_header)?;
        if id != CLUSTER {
            return None;
        }
        let (_, size_len) = vint(cluster_header.get(id_len..)?)?;
        let header = u64::try_from(id_len.checked_add(size_len)?).ok()?;
        self.cluster_at
            .checked_add(header)?
            .checked_add(self.relative)
    }

    /// Whether `bytes`, which start at the block (up to [`BLOCK_PROBE`] of them), are a
    /// `SimpleBlock` of this track, or a `BlockGroup` whose first Block is.
    #[must_use]
    pub fn is_block(&self, bytes: &[u8]) -> bool {
        let bytes = bytes.get(..BLOCK_PROBE).unwrap_or(bytes);
        block_track(bytes) == Some(self.track)
    }
}

/// The track number of the `SimpleBlock` or `BlockGroup` that starts `bytes`.
fn block_track(bytes: &[u8]) -> Option<u64> {
    let (id, id_len) = element_id(bytes)?;
    let (size, size_len) = vint(bytes.get(id_len..)?)?;
    let body = id_len.checked_add(size_len)?;
    match id {
        SIMPLE_BLOCK => vint(bytes.get(body..)?).map(|(track, _)| track),
        BLOCK_GROUP => {
            let end = usize::try_from(size)
                .ok()
                .and_then(|size| body.checked_add(size))
                .map_or(bytes.len(), |end| end.min(bytes.len()));
            let mut pos = body;
            while pos < end {
                let child = bytes.get(pos..)?;
                let (id, id_len) = element_id(child)?;
                let (size, size_len) = vint(child.get(id_len..)?)?;
                let child_body = id_len.checked_add(size_len)?;
                if id == BLOCK {
                    return vint(child.get(child_body..)?).map(|(track, _)| track);
                }
                pos = pos
                    .checked_add(child_body)?
                    .checked_add(usize::try_from(size).ok()?)?;
            }
            None
        }
        _ => None,
    }
}

/// An element ID and its length.
fn element_id(b: &[u8]) -> Option<(u32, usize)> {
    let len = b.first()?.leading_zeros() as usize + 1;
    if len > 4 {
        return None;
    }
    let id = b
        .get(..len)?
        .iter()
        .fold(0u32, |v, &x| (v << 8) | u32::from(x));
    Some((id, len))
}

/// An EBML variable-length integer with its marker bit removed, and its length.
fn vint(b: &[u8]) -> Option<(u64, usize)> {
    let first = *b.first()?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    let value = b
        .get(1..len)?
        .iter()
        .fold(u64::from(first) & (0xFF >> len), |v, &x| {
            (v << 8) | u64::from(x)
        });
    Some((value, len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mkv::{CuePoint, CuePosition};

    #[test]
    fn void_takes_the_smallest_size_field() {
        assert_eq!(void(0), None);
        assert_eq!(void(1), None);
        assert_eq!(void(2), Some(vec![VOID, 0x80]));
        assert_eq!(void(5), Some(vec![VOID, 0x83, 0, 0, 0]));
        // 126 zeros fit a 1-byte size (127 would be "unknown").
        let at_most_one = void(128).unwrap();
        assert_eq!(at_most_one[..2], [VOID, 0xFE]);
        assert_eq!(at_most_one.len(), 128);
        let two = void(129).unwrap();
        assert_eq!(two[..3], [VOID, 0x40, 0x7E]);
        assert_eq!(two.len(), 129);
        assert!(two[3..].iter().all(|&b| b == 0));
    }

    /// A `CuePoint` of `track` as bytes: `BB`, size, `CueTime` 0, one `CueTrackPositions`.
    fn point_bytes(track: u8) -> Vec<u8> {
        vec![0xBB, 0x88, 0xB3, 0x81, 0x00, 0xB7, 0x83, 0xF7, 0x81, track]
    }

    /// Cues at offset 100 holding `points` (track numbers) and then `stray` other bytes.
    fn cues(points: &[u8], stray: usize) -> Cues {
        let body_at = 105;
        let mut body = Vec::new();
        let mut list = Vec::new();
        for &track in points {
            let start = body_at + body.len() as u64;
            body.extend(point_bytes(track));
            list.push(CuePoint {
                time: 0,
                positions: vec![CuePosition {
                    track: u64::from(track),
                    cluster_at: 0,
                    relative: Some(0),
                }],
                range: ByteRange {
                    start,
                    end: body_at + body.len() as u64,
                },
            });
        }
        body.resize(body.len() + stray, 0xEC);
        Cues {
            element: ByteRange {
                start: 100,
                end: body_at + body.len() as u64,
            },
            body,
            points: list,
        }
    }

    #[test]
    fn a_one_byte_gap_is_refused() {
        assert_eq!(
            rewrite_cues(&cues(&[1, 3], 1), &[4].into()),
            Err(NoPatch::CuesGap)
        );
    }

    #[test]
    fn nothing_dropped_is_no_edit() {
        assert_eq!(rewrite_cues(&cues(&[1, 3], 0), &[4].into()), Ok(None));
    }

    #[test]
    fn dropped_points_become_one_void() {
        let edit = rewrite_cues(&cues(&[1, 3, 1], 0), &[3].into())
            .unwrap()
            .unwrap();
        assert_eq!(edit.at, 100);
        let mut expected = vec![0x1C, 0x53, 0xBB, 0x6B, 0x94];
        expected.extend(point_bytes(1));
        expected.extend(point_bytes(1));
        expected.extend([VOID, 0x88, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(edit.bytes, expected);
    }

    #[test]
    fn every_point_dropped_leaves_an_empty_body_and_a_void() {
        let edit = rewrite_cues(&cues(&[3, 4], 0), &[3, 4].into())
            .unwrap()
            .unwrap();
        let mut expected = vec![0x1C, 0x53, 0xBB, 0x6B, 0x80, VOID, 0x92];
        expected.resize(5 + 20, 0);
        assert_eq!(edit.bytes, expected);
    }

    #[test]
    fn a_point_naming_a_hidden_track_is_dropped_whole() {
        let position = |track| CuePosition {
            track,
            cluster_at: 0,
            relative: Some(0),
        };
        // One point of track 1 (10 bytes), then one of tracks 1 and 3 (15 bytes).
        let kept = point_bytes(1);
        let shared = vec![
            0xBB, 0x8D, 0xB3, 0x81, 0x00, 0xB7, 0x83, 0xF7, 0x81, 1, 0xB7, 0x83, 0xF7, 0x81, 3,
        ];
        let cues = Cues {
            element: ByteRange {
                start: 100,
                end: 130,
            },
            body: [kept.clone(), shared].concat(),
            points: vec![
                CuePoint {
                    time: 0,
                    positions: vec![position(1)],
                    range: ByteRange {
                        start: 105,
                        end: 115,
                    },
                },
                CuePoint {
                    time: 0,
                    positions: vec![position(1), position(3)],
                    range: ByteRange {
                        start: 115,
                        end: 130,
                    },
                },
            ],
        };
        let edit = rewrite_cues(&cues, &[3].into()).unwrap().unwrap();
        let mut expected = vec![0x1C, 0x53, 0xBB, 0x6B, 0x8A];
        expected.extend(kept);
        expected.extend([VOID, 0x8D]);
        expected.resize(30, 0);
        assert_eq!(edit.at, 100);
        assert_eq!(edit.bytes, expected);
    }

    #[test]
    fn short_or_foreign_bytes_are_no_block() {
        let block = HiddenBlock {
            track: 5,
            cluster_at: 1000,
            relative: 7,
        };
        assert_eq!(block.block_at(&[]), None);
        assert_eq!(block.block_at(&[0x1F, 0x43, 0xB6, 0x75]), None);
        assert_eq!(block.block_at(&[0x1A, 0x45, 0xDF, 0xA3, 0x81]), None);
        assert_eq!(block.block_at(&[0x1F, 0x43, 0xB6, 0x75, 0x81]), Some(1012));
        for bytes in [
            &[][..],
            &[0xA3],
            &[0xA3, 0x84],
            &[0xA3, 0x84, 0x86, 0, 0, 0x80],
            &[0xA0, 0x84, 0xA1, 0x82],
            &[0xEC, 0x84, 0x85, 0, 0, 0x80],
            &[0x00; 8],
        ] {
            assert!(!block.is_block(bytes), "{bytes:x?}");
        }
        assert!(block.is_block(&[0xA3, 0x84, 0x85, 0, 0, 0x80]));
        assert!(block.is_block(&[0xA0, 0x88, 0x9B, 0x81, 1, 0xA1, 0x83, 0x85, 0, 0]));
    }
}
