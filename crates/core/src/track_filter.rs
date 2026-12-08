//! Patches the subtitle tracks of a Matroska file without moving a byte.
//!
//! [`work_out`] takes what [`mkv::Reader`] read from a file's head, Tags and Cues and a
//! [`Mode`], and returns a [`Patch`]: edits of the same length as the bytes they replace,
//! and for [`Mode::Hide`] the blocks to void. The file size and every offset stay the same,
//! so byte ranges of the patched file line up with the original. When a patch cannot be
//! made safely, it returns the reason as a [`NoPatch`]. It does no I/O.
//!
//! - [`Mode::Trim`] (the default) keeps every track and removes the cue points of subtitle
//!   tracks: one edit rewrites the Cues element. Each `CuePoint` loses its subtitle
//!   `CueTrackPositions`, a point left with none is removed, and every other point keeps
//!   its bytes and its place.
//! - [`Mode::Hide`] decides which subtitle tracks to hide. Each hidden `TrackEntry` becomes
//!   a Void, the Cues lose the points of hidden tracks, and every block of a hidden track
//!   is listed, so its one-byte element ID becomes a Void ID. A cue point that names any
//!   hidden track is dropped whole, so a kept track's position in the same point (a video
//!   keyframe cued at the same time) goes with it.
//!
//! In [`Mode::Trim`], [`work_out_cues`] can serve thinner Cues than the trim: a
//! [`CuesVariant`] keeps fewer cue points, drops what a seek does not need from each kept
//! one, or voids the Cues. Each is still one or more same-length overwrites stored as a
//! [`Mode::Trim`] patch, and the default variant is the trim.

mod cues;

use std::borrow::Cow;
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::ByteRange;
use crate::mkv::{
    self, CLUSTER, CUE_BLOCK_NUMBER, CUE_DURATION, CUE_RELATIVE_POSITION, CUE_TRACK_POSITIONS,
    CUES, CuePoint, Cues, Mkv, Track, TrackKind, element_header, vint,
};

pub use self::cues::{BUDGET_BYTES_PER_POINT, CuesVariant, Keep, budget_every_ms, work_out_cues};

/// Files with at most this many subtitle tracks are left alone.
pub const SUBTITLE_THRESHOLD: usize = 8;
/// Bytes from the start of a block that [`HiddenBlock::is_block`] looks at.
pub const BLOCK_PROBE: usize = 64;
/// Bytes from the start of a Cluster that hold its whole header: a 4-byte ID and a size of
/// at most 8 bytes.
pub const CLUSTER_PROBE: usize = 12;

const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
/// The children a lean `CueTrackPositions` loses, exactly these three; every other child
/// (`CueTrack`, `CueClusterPosition`, `CueCodecState`, `CueReference`) stays.
const LEAN_DROPS: [u32; 3] = [CUE_RELATIVE_POSITION, CUE_DURATION, CUE_BLOCK_NUMBER];
/// The ID of an EBML Void element, which a hidden block's ID becomes.
pub const VOID: u8 = 0xEC;

/// What a patch does to a file's subtitle tracks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// Remove the cue points of subtitle tracks from the Cues. Every track is kept.
    #[default]
    Trim,
    /// Hide the surplus subtitle tracks, their blocks and the cue points that name them.
    Hide,
}

/// How to patch the subtitle tracks of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Patch {
    /// The mode the patch was worked out in.
    pub mode: Mode,
    /// Track numbers of the hidden tracks, in track order. Empty in [`Mode::Trim`].
    pub hidden: Vec<u64>,
    /// Same-length overwrites, in file order, never overlapping.
    pub edits: Vec<Edit>,
    /// Every block of a hidden track, distinct, in file order. Empty in [`Mode::Trim`].
    pub blocks: Vec<HiddenBlock>,
}

/// Overwrite the file bytes from `at` with `bytes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    #[error(
        "two TrackEntries share track number {track}, so its blocks and cue points cannot be told apart"
    )]
    DuplicateTrackNumber { track: u64 },
    #[error("the file has no Cues")]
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
    #[error("the Cues hold no cue points of subtitle tracks")]
    NoSubtitleCues,
    /// A [`CuesVariant`] other than the trim cannot be worked out for this file.
    #[error("the Cues variant cannot apply: {0}")]
    Variant(&'static str),
    /// A [`CuesVariant`] would serve the Cues byte for byte as they are.
    #[error("the Cues variant leaves the Cues as they are")]
    CuesUnchanged,
}

/// What [`work_out`] decided for one file, as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Patch(Patch),
    /// The [`NoPatch`] text.
    NoPatch {
        reason: String,
    },
}

impl From<Result<Patch, NoPatch>> for Outcome {
    fn from(result: Result<Patch, NoPatch>) -> Self {
        match result {
            Ok(patch) => Self::Patch(patch),
            Err(no) => Self::NoPatch {
                reason: no.to_string(),
            },
        }
    }
}

const fn corrupt(offset: u64, reason: &'static str) -> NoPatch {
    NoPatch::Unreadable(mkv::Error::Corrupt { offset, reason })
}

/// Works out the patch in `mode` for the file `read` describes.
///
/// [`Mode::Trim`] patches any file whose Cues name a subtitle track (a track whose kind is
/// [`TrackKind::Subtitle`]), with no threshold and no language rule. It refuses a file
/// with no Cues, with two `TrackEntries` that share a track number, or whose Cues name no
/// subtitle track ([`NoPatch::NoSubtitleCues`]). It also refuses Cues whose rewrite would
/// leave a 1-byte gap ([`NoPatch::CuesGap`]).
///
/// [`Mode::Hide`]'s rule: only a file with more than [`SUBTITLE_THRESHOLD`] subtitle tracks
/// is patched. It keeps the first English non-forced subtitle track and every English
/// forced one, and hides every other subtitle track. Video, audio and other tracks are
/// never hidden. A track is English when its language starts with `en`, in any case. A file
/// with no English subtitle track has every subtitle track hidden.
///
/// In [`Mode::Hide`], every block of a hidden track must be located: the track needs a
/// `NUMBER_OF_FRAMES` tag, every cue of the track a `CueRelativePosition`, and the distinct
/// cued positions must number exactly its frames.
pub fn work_out(read: Result<Mkv, mkv::Error>, mode: Mode) -> Result<Patch, NoPatch> {
    let mkv = read.map_err(|error| match error {
        mkv::Error::NotMatroska(why) => NoPatch::NotMatroska(why),
        other => NoPatch::Unreadable(other),
    })?;
    match mode {
        Mode::Trim => trim(&mkv),
        Mode::Hide => hide(&mkv),
    }
}

/// The [`Mode::Trim`] patch: one edit that rewrites the Cues without subtitle positions.
fn trim(mkv: &Mkv) -> Result<Patch, NoPatch> {
    let cues = mkv.cues.as_ref().ok_or(NoPatch::NoCues)?;
    unique_track_numbers(mkv)?;
    let subtitles = track_numbers(mkv, TrackKind::Subtitle);
    if !subtitles.iter().any(|&track| mkv.cue_count(track) > 0) {
        return Err(NoPatch::NoSubtitleCues);
    }
    let edit = trim_cues(cues, &cues.points, &subtitles, false)?.ok_or(NoPatch::NoSubtitleCues)?;
    Ok(trim_patch(vec![edit]))
}

/// A [`Mode::Trim`] patch of `edits`.
fn trim_patch(edits: Vec<Edit>) -> Patch {
    Patch {
        mode: Mode::Trim,
        hidden: Vec::new(),
        edits,
        blocks: Vec::new(),
    }
}

/// Track numbers of the tracks of `kind`, in track order.
fn track_numbers(mkv: &Mkv, kind: TrackKind) -> Vec<u64> {
    mkv.tracks
        .iter()
        .filter(|t| t.kind == kind)
        .map(|t| t.number)
        .collect()
}

/// Refuses two `TrackEntries` with one track number: their blocks and cues cannot be told
/// apart.
fn unique_track_numbers(mkv: &Mkv) -> Result<(), NoPatch> {
    let mut numbers = BTreeSet::new();
    for track in &mkv.tracks {
        if !numbers.insert(track.number) {
            return Err(NoPatch::DuplicateTrackNumber {
                track: track.number,
            });
        }
    }
    Ok(())
}

/// The [`Mode::Hide`] patch.
fn hide(mkv: &Mkv) -> Result<Patch, NoPatch> {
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
    unique_track_numbers(mkv)?;

    // Distinct already: each track's positions are distinct and track numbers are unique.
    let mut blocks = Vec::new();
    for track in &hidden {
        blocks.extend(located_blocks(mkv, cues, track)?);
    }
    blocks.sort_by_key(|b| (b.cluster_at, b.relative, b.track));

    let hidden_numbers: Vec<u64> = hidden.iter().map(|t| t.number).collect();
    let mut edits = void_edits(
        hidden.iter().map(|t| t.entry),
        "a TrackEntry too short to void",
    )?;
    if let Some(edit) = rewrite_cues(cues, &hidden_numbers)? {
        edits.push(edit);
    }
    let edits = in_file_order(edits, "a hidden TrackEntry overlaps the Cues")?;
    Ok(Patch {
        mode: Mode::Hide,
        hidden: hidden_numbers,
        edits,
        blocks,
    })
}

/// One Void edit over each of `ranges`, in their order; `too_short` names a range under the
/// 2 bytes a Void needs.
fn void_edits(
    ranges: impl IntoIterator<Item = ByteRange>,
    too_short: &'static str,
) -> Result<Vec<Edit>, NoPatch> {
    ranges
        .into_iter()
        .map(|range| {
            let bytes = void(range.len()).ok_or_else(|| corrupt(range.start, too_short))?;
            Ok(Edit {
                at: range.start,
                bytes,
            })
        })
        .collect()
}

/// `edits` sorted by offset; `overlap` names the refusal when two of them overlap.
fn in_file_order(mut edits: Vec<Edit>, overlap: &'static str) -> Result<Vec<Edit>, NoPatch> {
    edits.sort_by_key(|e| e.at);
    for pair in edits.windows(2) {
        if let [before, after] = pair
            && before.range().end > after.at
        {
            return Err(corrupt(after.at, overlap));
        }
    }
    Ok(edits)
}

/// The subtitle tracks to hide, in track order.
fn hidden_tracks<'a>(subtitles: &[&'a Track]) -> Vec<&'a Track> {
    let english = |t: &Track| {
        t.language
            .get(..2)
            .is_some_and(|l| l.eq_ignore_ascii_case("en"))
    };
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
fn rewrite_cues(cues: &Cues, hidden: &[u64]) -> Result<Option<Edit>, NoPatch> {
    let layout = CuesLayout::of(cues)?;
    let mut kept = Vec::new();
    for point in &cues.points {
        if point.positions.iter().any(|p| hidden.contains(&p.track)) {
            continue;
        }
        kept.push(layout.point_bytes(cues, point)?);
    }
    cues_edit(cues, &layout, &kept)
}

/// The Cues element holding only `points` (some of `cues.points`, in order), each without
/// the cue positions of `subtitles` (track numbers), laid out as [`rewrite_cues`] lays it
/// out. Each `CuePoint` that names a subtitle track loses its subtitle
/// `CueTrackPositions`; one left with none is removed. A rewritten point is its ID, a size
/// field of its old size field's length holding its new body length, then its other
/// children in order, each byte for byte, or with `lean` each `CueTrackPositions` without
/// its [`LEAN_DROPS`]. Without `lean`, a point that names no subtitle track keeps its
/// bytes. `None` when nothing is removed.
///
/// The `CuesGap` refusal stays though no file the reader accepts reaches it: the gap is
/// the old body length minus the new one, every removed part is a whole element of at
/// least 2 bytes (1-byte ID, 1-byte size), and every size field keeps its length, so a
/// trim that removes anything leaves a gap of at least 2. A stray byte in the Cues body,
/// the one other way to a gap of 1, makes the reader refuse the file.
// ponytail: the same two copies of the Cues as `rewrite_cues`, plus each rewritten point
// once more until the edit is assembled; the upgrade path is the same.
fn trim_cues<'a>(
    cues: &Cues,
    points: impl IntoIterator<Item = &'a CuePoint>,
    subtitles: &[u64],
    lean: bool,
) -> Result<Option<Edit>, NoPatch> {
    let layout = CuesLayout::of(cues)?;
    let mut kept: Vec<Cow<'_, [u8]>> = Vec::new();
    for point in points {
        let bytes = layout.point_bytes(cues, point)?;
        if !lean
            && point
                .positions
                .iter()
                .all(|p| !subtitles.contains(&p.track))
        {
            kept.push(Cow::Borrowed(bytes));
        } else if let Some(rewritten) = trim_point(bytes, point, subtitles, lean)
            .map_err(|reason| corrupt(point.range.start, reason))?
        {
            kept.push(Cow::Owned(rewritten));
        }
    }
    cues_edit(cues, &layout, &kept)
}

/// The `CuePoint` in `bytes` without the `CueTrackPositions` of `subtitles`; `None` when
/// it is left with none. `point.positions` holds one position per `CueTrackPositions`
/// child, in child order, as the reader read them from these bytes. With `lean`, each kept
/// `CueTrackPositions` also loses its [`LEAN_DROPS`] children (see [`without_children`]);
/// without it, each kept child keeps its bytes.
fn trim_point(
    bytes: &[u8],
    point: &CuePoint,
    subtitles: &[u64],
    lean: bool,
) -> Result<Option<Vec<u8>>, &'static str> {
    const BAD: &str = "a CuePoint unlike the one the reader read";
    let mut positions = point.positions.iter();
    let mut kept_any = false;
    let out = rewrite_children(bytes, BAD, |id, child| {
        if id != CUE_TRACK_POSITIONS {
            return Ok(Some(Cow::Borrowed(child)));
        }
        let position = positions.next().ok_or(BAD)?;
        if subtitles.contains(&position.track) {
            return Ok(None);
        }
        kept_any = true;
        Ok(Some(if lean {
            Cow::Owned(without_children(child, &LEAN_DROPS)?)
        } else {
            Cow::Borrowed(child)
        }))
    })?;
    if positions.next().is_some() {
        return Err(BAD);
    }
    Ok(kept_any.then_some(out))
}

/// The master element in `bytes` without its children whose IDs are in `drop`, each other
/// child byte for byte (see [`rewrite_children`]).
fn without_children(bytes: &[u8], drop: &[u32]) -> Result<Vec<u8>, &'static str> {
    rewrite_children(
        bytes,
        "a CueTrackPositions that cannot be read",
        |id, child| Ok((!drop.contains(&id)).then_some(Cow::Borrowed(child))),
    )
}

/// The master element in `bytes` with each child, in order, replaced by what `child` makes
/// of its ID and its whole bytes (`None` leaves it out): the old ID, a size field of the old
/// size field's length holding the new body length, then the new children. `bad` is the
/// refusal for bytes that are not one master element of known size. The new body must be no
/// longer than the old one, so it fits the old size field.
fn rewrite_children<'a>(
    bytes: &'a [u8],
    bad: &'static str,
    mut child: impl FnMut(u32, &'a [u8]) -> Result<Option<Cow<'a, [u8]>>, &'static str>,
) -> Result<Vec<u8>, &'static str> {
    let (_, header_len, size) = element_header(bytes).map_err(|_| bad)?;
    let id_len = bytes.first().ok_or(bad)?.leading_zeros() as usize + 1;
    let size_len = header_len.checked_sub(id_len).ok_or(bad)?;
    let body = bytes.get(header_len..).ok_or(bad)?;
    if size.and_then(|size| usize::try_from(size).ok()) != Some(body.len()) {
        return Err(bad);
    }
    // The old header first; its size field is overwritten once the new body is known.
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(bytes.get(..header_len).ok_or(bad)?);
    let mut pos = 0;
    while pos < body.len() {
        let rest = body.get(pos..).ok_or(bad)?;
        let (id, child_header, child_size) = element_header(rest).map_err(|_| bad)?;
        let end = child_size
            .and_then(|size| usize::try_from(size).ok())
            .and_then(|size| child_header.checked_add(size))
            .ok_or(bad)?;
        let whole = rest.get(..end).ok_or(bad)?;
        pos = pos.checked_add(end).ok_or(bad)?;
        if let Some(new) = child(id, whole)? {
            out.extend_from_slice(&new);
        }
    }
    let body_len = out.len().checked_sub(header_len).ok_or(bad)?;
    let size = size_field(body_len as u64, size_len).ok_or(bad)?;
    out.get_mut(id_len..header_len)
        .ok_or(bad)?
        .copy_from_slice(&size);
    Ok(out)
}

/// Where the Cues body starts, and the length of the Cues size field.
struct CuesLayout {
    body_at: u64,
    size_len: usize,
}

impl CuesLayout {
    fn of(cues: &Cues) -> Result<Self, NoPatch> {
        let element = cues.element;
        let bad = |reason| corrupt(element.start, reason);
        let body_at = element
            .end
            .checked_sub(cues.body.len() as u64)
            .ok_or_else(|| bad("Cues body longer than the element"))?;
        let size_len = body_at
            .checked_sub(element.start)
            .and_then(|header| header.checked_sub(CUES.to_be_bytes().len() as u64))
            .and_then(|len| usize::try_from(len).ok())
            .ok_or_else(|| bad("Cues header of an impossible length"))?;
        Ok(Self { body_at, size_len })
    }

    /// The bytes of `point`, header included, from the Cues body.
    fn point_bytes<'a>(&self, cues: &'a Cues, point: &CuePoint) -> Result<&'a [u8], NoPatch> {
        point
            .range
            .start
            .checked_sub(self.body_at)
            .zip(point.range.end.checked_sub(self.body_at))
            .and_then(|(start, end)| {
                let start = usize::try_from(start).ok()?;
                let end = usize::try_from(end).ok()?;
                cues.body.get(start..end)
            })
            .ok_or_else(|| corrupt(cues.element.start, "CuePoint outside the Cues body"))
    }
}

/// The edit that overwrites the Cues element with the Cues ID, a size field of the old
/// one's length, the `kept` points in order, then one Void to the old length. `None` when
/// they fill the old body exactly; [`NoPatch::CuesGap`] when they leave 1 byte.
fn cues_edit(
    cues: &Cues,
    layout: &CuesLayout,
    kept: &[impl AsRef<[u8]>],
) -> Result<Option<Edit>, NoPatch> {
    let element = cues.element;
    let bad = |reason| corrupt(element.start, reason);
    let kept_len: usize = kept.iter().map(|bytes| bytes.as_ref().len()).sum();
    let gap = cues
        .body
        .len()
        .checked_sub(kept_len)
        .ok_or_else(|| bad("CuePoints overlap"))?;
    match gap {
        0 => return Ok(None),
        1 => return Err(NoPatch::CuesGap),
        _ => {}
    }

    // Shorter than the old body, so it fits the old size field when that body did.
    let size = size_field(kept_len as u64, layout.size_len)
        .ok_or_else(|| bad("Cues header of an impossible length"))?;
    let mut bytes = Vec::with_capacity(usize::try_from(element.len()).unwrap_or_default());
    bytes.extend_from_slice(&CUES.to_be_bytes());
    bytes.extend_from_slice(&size);
    for point in kept {
        bytes.extend_from_slice(point.as_ref());
    }
    bytes.extend(void(gap as u64).ok_or(NoPatch::CuesGap)?);
    Ok(Some(Edit {
        at: element.start,
        bytes,
    }))
}

/// A Void element exactly `total` bytes long: the smallest size field that fits, then
/// zeros. `None` below 2 bytes or past the largest 8-byte size.
fn void(total: u64) -> Option<Vec<u8>> {
    (1..=8).find_map(|size_len| {
        let size = size_field(total.checked_sub(1 + size_len as u64)?, size_len)?;
        let mut out = Vec::with_capacity(usize::try_from(total).ok()?);
        out.push(VOID);
        out.extend_from_slice(&size);
        out.resize(usize::try_from(total).ok()?, 0);
        Some(out)
    })
}

/// `value` as an EBML size field of exactly `len` bytes (1 to 8). `None` when it does not
/// fit: all ones is "unknown size", so the largest value is two below the marker bit.
fn size_field(value: u64, len: usize) -> Option<Vec<u8>> {
    if !(1..=8).contains(&len) {
        return None;
    }
    let marker = 1u64 << (7 * len);
    if value > marker - 2 {
        return None;
    }
    Some((value | marker).to_be_bytes().get(8 - len..)?.to_vec())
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
            let Some(at) = rest(file, block.cluster_at).and_then(|header| block.block_at(header))
            else {
                continue;
            };
            if !rest(file, at).is_some_and(|bytes| block.is_block(bytes)) {
                continue;
            }
            if let Some(id) = usize::try_from(at).ok().and_then(|at| file.get_mut(at)) {
                *id = VOID;
            }
        }
    }
}

/// The bytes of `file` from `at` to its end.
fn rest(file: &[u8], at: u64) -> Option<&[u8]> {
    file.get(usize::try_from(at).ok()?..)
}

impl HiddenBlock {
    /// The block's absolute offset, from the first bytes of its Cluster (up to
    /// [`CLUSTER_PROBE`]). `None` unless they start a Cluster header.
    #[must_use]
    pub fn block_at(&self, cluster_header: &[u8]) -> Option<u64> {
        let (id, header, _) = element_header(cluster_header).ok()?;
        if id != CLUSTER {
            return None;
        }
        let header = u64::try_from(header).ok()?;
        self.cluster_at
            .checked_add(header)?
            .checked_add(self.relative)
    }

    /// Whether `bytes`, which start at the block (up to [`BLOCK_PROBE`] of them), are a
    /// `SimpleBlock` of this track, or a `BlockGroup` whose first Block is.
    ///
    /// Everything it reads stays inside the declared sizes: a `SimpleBlock`'s track number
    /// ends within its body; a `BlockGroup`'s children up to its Block, and the Block's
    /// track number, end within the group, and that number ends within the Block's body.
    /// An element of unknown size is no block, and so is one whose bytes up to its track
    /// number are not all in `bytes`.
    #[must_use]
    pub fn is_block(&self, bytes: &[u8]) -> bool {
        let bytes = bytes.get(..BLOCK_PROBE).unwrap_or(bytes);
        block_track(bytes) == Some(self.track)
    }
}

/// The track number of the `SimpleBlock` or `BlockGroup` that starts `bytes`, read only
/// inside the declared sizes (see [`HiddenBlock::is_block`]).
fn block_track(bytes: &[u8]) -> Option<u64> {
    let (id, body, size) = element_header(bytes).ok()?;
    let end = body.checked_add(usize::try_from(size?).ok()?)?;
    match id {
        SIMPLE_BLOCK => track_within(bytes, body, end),
        BLOCK_GROUP => {
            let mut pos = body;
            while pos < end {
                let child = bytes.get(pos..)?;
                let (id, child_header, size) = element_header(child).ok()?;
                let child_body = pos.checked_add(child_header)?;
                let child_end = child_body.checked_add(usize::try_from(size?).ok()?)?;
                if child_end > end {
                    return None;
                }
                if id == BLOCK {
                    return track_within(bytes, child_body, child_end);
                }
                pos = child_end;
            }
            None
        }
        _ => None,
    }
}

/// The track number that starts the block body at `body`, when it ends by `end`.
fn track_within(bytes: &[u8], body: usize, end: usize) -> Option<u64> {
    let (track, len) = vint(bytes.get(body..)?).ok()?;
    (body.checked_add(len)? <= end).then_some(track)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mkv::CuePosition;

    /// [`trim_cues`] over every point, as the trim calls it.
    fn trim_all(cues: &Cues, subtitles: &[u64]) -> Result<Option<Edit>, NoPatch> {
        trim_cues(cues, &cues.points, subtitles, false)
    }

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
        assert_eq!(rewrite_cues(&cues(&[1, 3], 1), &[4]), Err(NoPatch::CuesGap));
    }

    #[test]
    fn nothing_dropped_is_no_edit() {
        assert_eq!(rewrite_cues(&cues(&[1, 3], 0), &[4]), Ok(None));
    }

    #[test]
    fn dropped_points_become_one_void() {
        let edit = rewrite_cues(&cues(&[1, 3, 1], 0), &[3]).unwrap().unwrap();
        assert_eq!(edit.at, 100);
        let mut expected = vec![0x1C, 0x53, 0xBB, 0x6B, 0x94];
        expected.extend(point_bytes(1));
        expected.extend(point_bytes(1));
        expected.extend([VOID, 0x88, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(edit.bytes, expected);
    }

    #[test]
    fn every_point_dropped_leaves_an_empty_body_and_a_void() {
        let edit = rewrite_cues(&cues(&[3, 4], 0), &[3, 4]).unwrap().unwrap();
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
        let edit = rewrite_cues(&cues, &[3]).unwrap().unwrap();
        let mut expected = vec![0x1C, 0x53, 0xBB, 0x6B, 0x8A];
        expected.extend(kept);
        expected.extend([VOID, 0x8D]);
        expected.resize(30, 0);
        assert_eq!(edit.at, 100);
        assert_eq!(edit.bytes, expected);
    }

    #[test]
    fn trim_a_one_byte_gap_is_refused() {
        // No file reaches this (see `trim_cues`): only the stray byte is left out.
        assert_eq!(trim_all(&cues(&[1, 3], 1), &[4]), Err(NoPatch::CuesGap));
    }

    #[test]
    fn trim_with_no_subtitle_position_is_no_edit() {
        assert_eq!(trim_all(&cues(&[1, 3], 0), &[4]), Ok(None));
    }

    #[test]
    fn trim_removes_a_point_left_with_no_position() {
        let edit = trim_all(&cues(&[1, 3, 1], 0), &[3]).unwrap().unwrap();
        assert_eq!(edit.at, 100);
        let mut expected = vec![0x1C, 0x53, 0xBB, 0x6B, 0x94];
        expected.extend(point_bytes(1));
        expected.extend(point_bytes(1));
        expected.extend([VOID, 0x88, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(edit.bytes, expected);
    }

    #[test]
    fn trim_keeps_the_other_positions_of_a_mixed_point() {
        let position = |track| CuePosition {
            track,
            cluster_at: 0,
            relative: Some(0),
        };
        // One point of track 1 (10 bytes), then one of tracks 1, 3 and 2 whose size field
        // is 2 bytes long (21 bytes).
        let alone = point_bytes(1);
        let mixed = vec![
            0xBB, 0x40, 0x12, 0xB3, 0x81, 0x00, 0xB7, 0x83, 0xF7, 0x81, 1, 0xB7, 0x83, 0xF7, 0x81,
            3, 0xB7, 0x83, 0xF7, 0x81, 2,
        ];
        let cues = Cues {
            element: ByteRange {
                start: 100,
                end: 136,
            },
            body: [alone.clone(), mixed].concat(),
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
                    positions: vec![position(1), position(3), position(2)],
                    range: ByteRange {
                        start: 115,
                        end: 136,
                    },
                },
            ],
        };
        let edit = trim_all(&cues, &[3]).unwrap().unwrap();
        let mut expected = vec![0x1C, 0x53, 0xBB, 0x6B, 0x9A];
        expected.extend(alone);
        expected.extend([
            0xBB, 0x40, 0x0D, 0xB3, 0x81, 0x00, 0xB7, 0x83, 0xF7, 0x81, 1, 0xB7, 0x83, 0xF7, 0x81,
            2,
        ]);
        expected.extend([VOID, 0x83, 0, 0, 0]);
        assert_eq!(edit.at, 100);
        assert_eq!(edit.bytes, expected);
    }

    #[test]
    fn lean_keeps_only_the_track_and_the_cluster_of_each_kept_position() {
        let position = |track| CuePosition {
            track,
            cluster_at: 0,
            relative: Some(0),
        };
        // CueTime 7, then CueTrackPositions of track 1 whose size field is 2 bytes long
        // (CueTrack, CueClusterPosition, CueRelativePosition, CueDuration,
        // CueBlockNumber), then one of track 3.
        let bytes = [
            0xBB, 0x9B, 0xB3, 0x81, 0x07, 0xB7, 0x40, 0x10, 0xF7, 0x81, 1, 0xF1, 0x81, 0x20, 0xF0,
            0x81, 0x05, 0xB2, 0x81, 0x09, 0x53, 0x78, 0x81, 0x02, 0xB7, 0x83, 0xF7, 0x81, 3,
        ];
        let point = CuePoint {
            time: 7,
            positions: vec![position(1), position(3)],
            range: ByteRange::default(),
        };
        let lean = trim_point(&bytes, &point, &[3], true).unwrap().unwrap();
        assert_eq!(
            lean,
            [
                0xBB, 0x8C, 0xB3, 0x81, 0x07, 0xB7, 0x40, 0x06, 0xF7, 0x81, 1, 0xF1, 0x81, 0x20
            ]
        );
        // Without `lean`, the kept position keeps its bytes.
        let trimmed = trim_point(&bytes, &point, &[3], false).unwrap().unwrap();
        assert_eq!(trimmed[2..], bytes[2..24]);
        assert_eq!(trimmed[1], 0x96); // a 22-byte body
    }

    #[test]
    fn trim_refuses_a_point_unlike_its_positions() {
        // The reader saw two positions; the bytes hold one.
        let mut cues = cues(&[1], 0);
        let positions = &mut cues.points[0].positions;
        positions.push(positions[0].clone());
        assert!(matches!(
            trim_all(&cues, &[1]),
            Err(NoPatch::Unreadable(mkv::Error::Corrupt { offset: 105, .. }))
        ));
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

    #[test]
    fn a_track_number_past_the_declared_size_is_no_block() {
        let block = HiddenBlock {
            track: 5,
            cluster_at: 0,
            relative: 0,
        };
        for bytes in [
            // A SimpleBlock of size 0, track 5 right after it.
            &[0xA3, 0x80, 0x85, 0, 0, 0x80][..],
            // A Block of size 0 inside a group that would hold track 5.
            &[0xA0, 0x86, 0xA1, 0x80, 0x85, 0, 0, 0x80],
            // A group that ends before its Block.
            &[0xA0, 0x82, 0x9B, 0x80, 0xA1, 0x83, 0x85, 0, 0],
            // A Block that runs past the end of its group.
            &[0xA0, 0x83, 0xA1, 0x83, 0x85, 0, 0],
            // A group that ends inside the Block's header.
            &[0xA0, 0x81, 0xA1, 0x83, 0x85, 0, 0],
            // Unknown sizes: the SimpleBlock, the group, the Block.
            &[0xA3, 0xFF, 0x85, 0, 0, 0x80],
            &[0xA0, 0xFF, 0xA1, 0x83, 0x85, 0, 0],
            &[0xA0, 0x85, 0xA1, 0xFF, 0x85, 0, 0],
            // A 2-byte track number cut off by the Block's size.
            &[0xA0, 0x84, 0xA1, 0x81, 0x40, 0x05],
        ] {
            assert!(!block.is_block(bytes), "{bytes:x?}");
        }
        // A 2-byte track number that fits.
        assert!(block.is_block(&[0xA0, 0x84, 0xA1, 0x82, 0x40, 0x05]));
    }

    #[test]
    fn apply_leaves_a_malformed_block() {
        let patch = Patch {
            mode: Mode::Hide,
            hidden: vec![5],
            edits: Vec::new(),
            blocks: vec![HiddenBlock {
                track: 5,
                cluster_at: 0,
                relative: 0,
            }],
        };
        let cluster = [0x1F, 0x43, 0xB6, 0x75, 0x88];
        for block in [
            &[0xA3, 0x80, 0x85, 0, 0, 0x80][..],
            &[0xA0, 0x86, 0xA1, 0x80, 0x85, 0, 0, 0x80],
        ] {
            let file = [&cluster[..], block].concat();
            let mut patched = file.clone();
            patch.apply(&mut patched);
            assert_eq!(patched, file, "{block:x?}");
        }
        let file = [&cluster[..], &[0xA3, 0x84, 0x85, 0, 0, 0x80]].concat();
        let mut patched = file.clone();
        patch.apply(&mut patched);
        assert_eq!(patched[5], VOID);
        assert_eq!(patched[6..], file[6..]);
    }
}
