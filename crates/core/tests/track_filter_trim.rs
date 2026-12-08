//! The track-filter patch in trim mode against generated files.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::ops::Range;

use infinidysk_core::mkv::{CuePoint, CuePosition, Error, Mkv, Reader, Step, TrackKind};
use infinidysk_core::track_filter::{Mode, NoPatch, Patch, work_out};
use infinidysk_testkit::{Corpus, GeneratedMkv, MkvSpec, SubtitleSpec};

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_NUMBER: u32 = 0xD7;
const CUES: u32 = 0x1C53_BB6B;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK: u32 = 0xF7;
const CUE_RELATIVE_POSITION: u32 = 0xF0;
const VOID: u8 = 0xEC;

/// Reads the whole file in one call, as a caller holding all of it does.
fn read(data: &[u8]) -> Result<Mkv, Error> {
    match Reader::new(data.len() as u64).next(0, data) {
        Ok(Step::Done(mkv)) => Ok(mkv),
        Ok(Step::Need(range)) => panic!("the whole file is in the buffer, yet {range:?}"),
        Err(error) => Err(error),
    }
}

fn patch(data: &[u8]) -> Result<Patch, NoPatch> {
    work_out(read(data), Mode::Trim)
}

fn range(r: &Range<u64>) -> Range<usize> {
    usize::try_from(r.start).unwrap()..usize::try_from(r.end).unwrap()
}

/// Track numbers of the subtitle tracks the reader sees in `mkv`.
fn subtitles(mkv: &Mkv) -> Vec<u64> {
    mkv.tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .map(|t| t.number)
        .collect()
}

/// Each cue point as (time, positions), without the positions of `subtitles` and without
/// a point left with none.
fn without(points: Vec<CuePoint>, subtitles: &[u64]) -> Vec<(u64, Vec<CuePosition>)> {
    points
        .into_iter()
        .map(|p| {
            let positions: Vec<_> = p
                .positions
                .into_iter()
                .filter(|q| !subtitles.contains(&q.track))
                .collect();
            (p.time, positions)
        })
        .filter(|(_, positions)| !positions.is_empty())
        .collect()
}

/// Checks a trim patch of `file` and returns the patched file.
fn check(file: &GeneratedMkv, patch: &Patch) -> Vec<u8> {
    // One edit over exactly the Cues element; nothing hidden, no block listed.
    let [edit] = patch.edits.as_slice() else {
        panic!("{} edits", patch.edits.len());
    };
    assert_eq!(
        patch,
        &Patch {
            mode: Mode::Trim,
            hidden: vec![],
            edits: vec![edit.clone()],
            blocks: vec![],
        }
    );
    let replaced = edit.range();
    assert_eq!(replaced.start..replaced.end, file.cues);

    // The file keeps its length and every byte outside the Cues.
    let mut patched = file.data.clone();
    patch.apply(&mut patched);
    assert_eq!(patched.len(), file.data.len());
    for (at, (before, after)) in file.data.iter().zip(&patched).enumerate() {
        if before != after {
            assert!(file.cues.contains(&(at as u64)), "byte {at} changed");
        }
    }
    assert_ne!(patched, file.data, "the Cues are unchanged");

    // Edits laid over any window give the same bytes as over the whole file.
    for chunk in [1, 7, 1000, 4096] {
        let mut windowed = file.data.clone();
        for (index, window) in windowed.chunks_mut(chunk).enumerate() {
            patch.apply_edits((index * chunk) as u64, window);
        }
        assert_eq!(windowed, patched, "windows of {chunk}");
    }

    // The same tracks, and only the cue positions of other tracks, in order.
    let original = read(&file.data).unwrap();
    let reread = read(&patched).unwrap();
    assert_eq!(reread.tracks, original.tracks);
    let subtitles = subtitles(&original);
    let original_points = original.cues.unwrap().points;
    assert!(
        original_points
            .iter()
            .flat_map(|p| &p.positions)
            .any(|q| subtitles.contains(&q.track)),
        "no subtitle cue to trim"
    );
    let reread_points = reread.cues.unwrap().points;

    // Every point with no subtitle position keeps its bytes (matched by order among the
    // points left after the trim).
    let left = original_points
        .iter()
        .filter(|p| p.positions.iter().any(|q| !subtitles.contains(&q.track)));
    let mut unchanged = 0;
    for (before, after) in left.zip(&reread_points) {
        if before
            .positions
            .iter()
            .all(|q| !subtitles.contains(&q.track))
        {
            let before = range(&(before.range.start..before.range.end));
            let after = range(&(after.range.start..after.range.end));
            assert_eq!(patched[after], file.data[before]);
            unchanged += 1;
        }
    }
    assert!(unchanged > 0, "no cue point without a subtitle position");

    let reread_points: Vec<_> = reread_points
        .into_iter()
        .map(|p| (p.time, p.positions))
        .collect();
    assert_eq!(reread_points, without(original_points, &subtitles));
    patched
}

/// Retags one video keyframe's `CueTrackPositions` in `file` so it names the audio track
/// (2) and points at its Cluster's first audio block: the first keyframe whose
/// `CueRelativePosition` is long enough to hold that block's. Every length stays the same.
/// The generator never cues audio.
fn cue_one_audio_block(file: &mut GeneratedMkv) {
    let cues = find(&top(file), CUES);
    let video: Vec<_> = children(&file.data, cues.2, cues.3)
        .into_iter()
        .filter(|c| c.0 == CUE_POINT)
        .flat_map(|point| children(&file.data, point.2, point.3))
        .filter(|c| c.0 == CUE_TRACK_POSITIONS)
        .map(|positions| children(&file.data, positions.2, positions.3))
        .filter(|fields| {
            let track = find(fields, CUE_TRACK);
            uint(&file.data[track.2..track.3]) == 1
        })
        .collect();
    // One video keyframe cued per Cluster, in Cluster order.
    let keyframes: Vec<_> = file
        .blocks
        .iter()
        .filter(|b| b.track == 1 && b.cued)
        .collect();
    assert_eq!(video.len(), keyframes.len());
    let audio = |cluster_at| {
        file.blocks
            .iter()
            .find(|b| b.track == 2 && b.cluster_at == cluster_at)
            .unwrap()
            .relative
    };
    let fits = |fields: &[(u32, usize, usize, usize)], relative: u64| {
        let field = find(fields, CUE_RELATIVE_POSITION);
        relative < 1 << (8 * (field.3 - field.2))
    };
    let (fields, relative) = video
        .iter()
        .zip(&keyframes)
        .map(|(fields, keyframe)| (fields, audio(keyframe.cluster_at)))
        .find(|(fields, relative)| fits(fields, *relative))
        .expect("a keyframe whose CueRelativePosition can hold the first audio block's");
    let track = find(fields, CUE_TRACK);
    assert_eq!(track.3 - track.2, 1);
    file.data[track.2] = 2;
    let field = find(fields, CUE_RELATIVE_POSITION);
    let len = field.3 - field.2;
    file.data[field.2..field.3].copy_from_slice(&relative.to_be_bytes()[8 - len..]);
}

#[test]
fn many_subtitles_keep_every_track_and_lose_their_cues() {
    let mut file = MkvSpec::many_subtitles(15, 1025).generate();
    cue_one_audio_block(&mut file);
    let original = read(&file.data).unwrap();
    assert!(
        original
            .cues
            .unwrap()
            .points
            .iter()
            .flat_map(|p| &p.positions)
            .any(|q| q.track == 2)
    );
    let patch = patch(&file.data).unwrap();
    let patched = check(&file, &patch);
    // Exactly the video and audio positions are left: 5 video keyframes and 1 audio block.
    let tracks: Vec<_> = read(&patched)
        .unwrap()
        .cues
        .unwrap()
        .points
        .into_iter()
        .flat_map(|p| p.positions)
        .map(|q| q.track)
        .collect();
    assert_eq!(tracks.iter().filter(|&&t| t == 1).count(), 5);
    assert_eq!(tracks.iter().filter(|&&t| t == 2).count(), 1);
    assert_eq!(tracks.len(), 6);
}

/// A generated file with a `CuePoint` that holds a subtitle and a video position: a
/// subtitle block at the start of a Cluster, cued with that Cluster's keyframe. The seed
/// was found once by search.
fn mixed_spec() -> MkvSpec {
    MkvSpec {
        clusters: 20,
        ..MkvSpec::many_subtitles(15, 1026)
    }
}

#[test]
fn a_mixed_point_keeps_its_other_positions_byte_for_byte() {
    let file = mixed_spec().generate();
    let original = read(&file.data).unwrap();
    let subtitles = subtitles(&original);
    let points = &original.cues.as_ref().unwrap().points;
    let mixed = points
        .iter()
        .find(|p| {
            p.positions.iter().any(|q| subtitles.contains(&q.track))
                && p.positions.iter().any(|q| !subtitles.contains(&q.track))
        })
        .expect("the fixture has a CuePoint with a subtitle and a video position");

    // Its expected bytes: its ID, a size field of its old size field's length, then its
    // children without the subtitle CueTrackPositions.
    let bytes = &file.data[range(&(mixed.range.start..mixed.range.end))];
    assert_eq!(bytes[0], 0xBB);
    let (_, size_len) = vint(&bytes[1..]);
    let mut body = Vec::new();
    for child in children(bytes, 1 + size_len, bytes.len()) {
        if child.0 == CUE_TRACK_POSITIONS {
            let track = find(&children(bytes, child.2, child.3), CUE_TRACK);
            if subtitles.contains(&uint(&bytes[track.2..track.3])) {
                continue;
            }
        }
        body.extend_from_slice(&bytes[child.1..child.3]);
    }
    let mut expected = vec![0xBB];
    let size = body.len() as u64 | (1 << (7 * size_len));
    expected.extend_from_slice(&size.to_be_bytes()[8 - size_len..]);
    expected.extend(body);
    assert!(expected.len() < bytes.len());

    let patch = patch(&file.data).unwrap();
    let patched = check(&file, &patch);
    let reread = read(&patched).unwrap();
    let rewritten = reread
        .cues
        .unwrap()
        .points
        .into_iter()
        .find(|p| p.time == mixed.time)
        .unwrap();
    let at = range(&(rewritten.range.start..rewritten.range.end));
    assert_eq!(patched[at], expected);
}

#[test]
fn one_subtitle_track_not_in_english_is_trimmed() {
    let mut spec = MkvSpec::many_subtitles(1, 1025);
    spec.subtitles[0] = SubtitleSpec::new(Some("fre"), Some("fr"), false);
    let file = spec.generate();
    let patch = patch(&file.data).unwrap();
    check(&file, &patch);
    // Hide mode leaves the same file alone.
    assert_eq!(
        work_out(read(&file.data), Mode::Hide),
        Err(NoPatch::FewSubtitles { subtitles: 1 })
    );
}

#[test]
fn no_subtitle_cue_points() {
    let spec = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(15, 1025)
    };
    let file = spec.generate();
    assert!(read(&file.data).unwrap().cues.is_some());
    assert_eq!(patch(&file.data), Err(NoPatch::NoSubtitleCues));
}

#[test]
fn no_cues() {
    let mut file = MkvSpec::many_subtitles(15, 1025).generate();
    let seek_head = find(&top(&file), SEEK_HEAD);
    let seek = children(&file.data, seek_head.2, seek_head.3)
        .into_iter()
        .filter(|c| c.0 == SEEK)
        .find(|seek| {
            let id = find(&children(&file.data, seek.2, seek.3), SEEK_ID);
            file.data[id.2..id.3] == CUES.to_be_bytes()
        })
        .unwrap();
    void_out(&mut file.data, seek.1..seek.3);
    void_out(&mut file.data, range(&file.cues));
    assert!(read(&file.data).unwrap().cues.is_none());
    assert_eq!(patch(&file.data), Err(NoPatch::NoCues));
}

#[test]
fn two_entries_with_one_track_number_are_refused() {
    let mut file = MkvSpec::many_subtitles(15, 1025).generate();
    // Track 6's 1-byte TrackNumber becomes 5.
    let entry = range(&file.tracks[5].entry);
    let number = find(
        &children(&file.data, entry.start + 2, entry.end),
        TRACK_NUMBER,
    );
    assert_eq!(file.data[number.2..number.3], [6]);
    file.data[number.2] = 5;
    assert_eq!(
        patch(&file.data),
        Err(NoPatch::DuplicateTrackNumber { track: 5 })
    );
}

#[test]
fn not_matroska() {
    let random = Corpus::generate(3, 1, 4096).data;
    let mut other_doc_type = MkvSpec::many_subtitles(10, 7).generate().data;
    let at = other_doc_type
        .windows(8)
        .position(|w| w == b"matroska")
        .unwrap();
    other_doc_type[at..at + 8].copy_from_slice(b"ebmltest");
    for data in [random.as_slice(), &[], &other_doc_type] {
        let result = patch(data);
        assert!(matches!(result, Err(NoPatch::NotMatroska(_))), "{result:?}");
    }
}

#[test]
fn unreadable() {
    let file = MkvSpec::many_subtitles(10, 7).generate();
    for cut in [file.head.end / 2, file.cues.start + 20, file.cues.end - 1] {
        let result = patch(&file.data[..usize::try_from(cut).unwrap()]);
        assert!(
            matches!(result, Err(NoPatch::Unreadable(Error::Truncated { .. }))),
            "cut at {cut}: {result:?}"
        );
    }
    let mut corrupt = file.data.clone();
    corrupt[find(&top(&file), TRACKS).1 + 4] = 0x00;
    let result = patch(&corrupt);
    assert!(
        matches!(result, Err(NoPatch::Unreadable(Error::Corrupt { .. }))),
        "{result:?}"
    );
}

#[test]
fn trim_is_the_default_and_hide_is_recorded() {
    assert_eq!(Mode::default(), Mode::Trim);
    let file = MkvSpec::many_subtitles(34, 1025).generate();
    assert_eq!(
        work_out(read(&file.data), Mode::Hide).unwrap().mode,
        Mode::Hide
    );
}

#[test]
fn byte_flips_never_panic() {
    let file = MkvSpec::many_subtitles(10, 7).generate();
    for r in [&file.head, &file.cues, file.tags.as_ref().unwrap()] {
        for at in range(r) {
            for flip in [0xFF, 0x01, 0x80] {
                let mut data = file.data.clone();
                data[at] ^= flip;
                if let Ok(patch) = patch(&data) {
                    patch.apply(&mut data);
                }
            }
        }
    }
    let patch = patch(&file.data).unwrap();
    let mut data = file.data.clone();
    for at in range(&file.clusters) {
        for flip in [0xFF, 0x01, 0x80] {
            data.copy_from_slice(&file.data);
            data[at] ^= flip;
            patch.apply(&mut data);
        }
    }
}

/// Overwrites `range` with a Void element of the same length.
fn void_out(data: &mut [u8], range: Range<usize>) {
    let len = range.len();
    let mut void = vec![VOID];
    if len <= 128 {
        void.push(0x80 | u8::try_from(len - 2).unwrap());
    } else {
        void.extend_from_slice(&((len - 9) as u64 | (1 << 56)).to_be_bytes());
    }
    void.resize(len, 0);
    data[range].copy_from_slice(&void);
}

/// (ID, start, data start, end) of each child element in `start..end`.
fn children(data: &[u8], start: usize, end: usize) -> Vec<(u32, usize, usize, usize)> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos < end {
        let id_len = data[pos].leading_zeros() as usize + 1;
        let id = data[pos..pos + id_len]
            .iter()
            .fold(0u32, |v, &b| (v << 8) | u32::from(b));
        let (size, size_len) = vint(&data[pos + id_len..]);
        let body = pos + id_len + size_len;
        let element_end = body + usize::try_from(size).unwrap();
        out.push((id, pos, body, element_end));
        pos = element_end;
    }
    out
}

fn vint(b: &[u8]) -> (u64, usize) {
    let len = b[0].leading_zeros() as usize + 1;
    let first = u64::from(b[0]) & (0xFF >> len);
    let value = b[1..len]
        .iter()
        .fold(first, |v, &x| (v << 8) | u64::from(x));
    (value, len)
}

/// An unsigned integer element's body as a number.
fn uint(b: &[u8]) -> u64 {
    b.iter().fold(0, |v, &x| (v << 8) | u64::from(x))
}

fn find(list: &[(u32, usize, usize, usize)], id: u32) -> (u32, usize, usize, usize) {
    *list.iter().find(|c| c.0 == id).unwrap()
}

/// The Segment's top-level children.
fn top(file: &GeneratedMkv) -> Vec<(u32, usize, usize, usize)> {
    let data = &file.data;
    let segment = find(&children(data, 0, data.len()), SEGMENT);
    children(data, segment.2, segment.3)
}
