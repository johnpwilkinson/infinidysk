//! The track-filter patch against generated files whose content is recorded.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeSet;
use std::ops::Range;

use infinidysk_core::mkv::{Error, Mkv, Reader, Step};
use infinidysk_core::track_filter::{Mode, NoPatch, Patch, work_out};
use infinidysk_testkit::mkv::{CLUSTER_HEADER, TRACK_SUBTITLE};
use infinidysk_testkit::{Corpus, GeneratedMkv, MkvSpec, SubtitleSpec};
use sha2::{Digest, Sha256};

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_NUMBER: u32 = 0xD7;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_RELATIVE_POSITION: u32 = 0xF0;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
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
    work_out(read(data), Mode::Hide)
}

/// Matroska codes that are not English, for Language-only subtitle tracks.
const OTHER: &[&str] = &[
    "fre", "spa", "ita", "por", "dut", "swe", "dan", "fin", "nor", "pol", "cze", "hun", "gre",
    "tur", "rus", "ukr", "ara", "heb", "hin", "tha", "vie", "ind", "may", "chi", "jpn", "kor",
    "rum", "bul", "hrv", "slv",
];

/// Proof fixture A: 34 subtitle tracks with only a Language element, English first, one
/// forced track that is not English, no English forced track.
fn fixture_a() -> MkvSpec {
    let subtitles = (0..34)
        .map(|i| match i {
            0 => SubtitleSpec::new(Some("eng"), None, false),
            1 => SubtitleSpec::new(Some("ger"), None, true),
            _ => SubtitleSpec::new(Some(OTHER[(i - 2) % OTHER.len()]), None, false),
        })
        .collect();
    MkvSpec {
        subtitles,
        ..MkvSpec::many_subtitles(0, 1025)
    }
}

/// Proof fixture B: 10 subtitle tracks, each with one language element or none, the first
/// English one written only as `en-GB`, no English forced track.
fn fixture_b() -> MkvSpec {
    let subtitles = vec![
        SubtitleSpec::new(Some("ger"), None, false),
        SubtitleSpec::new(None, Some("fr"), false),
        SubtitleSpec::new(None, Some("en-GB"), false),
        SubtitleSpec::new(None, None, false),
        SubtitleSpec::new(Some("eng"), None, false),
        SubtitleSpec::new(None, Some("es"), false),
        SubtitleSpec::new(Some("ita"), None, true),
        SubtitleSpec::new(None, Some("pt-BR"), false),
        SubtitleSpec::new(Some("jpn"), None, false),
        SubtitleSpec::new(None, Some("ko"), false),
    ];
    MkvSpec {
        subtitles,
        ..MkvSpec::many_subtitles(0, 1026)
    }
}

fn sha256(data: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(data)
        .iter()
        .fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

fn range(r: &Range<u64>) -> Range<usize> {
    usize::try_from(r.start).unwrap()..usize::try_from(r.end).unwrap()
}

/// Checks a patch against the generator's record of `file`, with `hidden` the track
/// numbers it must hide, and returns the fully patched file.
fn check(file: &GeneratedMkv, patch: &Patch, hidden: &[u64]) -> Vec<u8> {
    assert_eq!(patch.hidden, hidden);
    let entries: Vec<Range<u64>> = file
        .tracks
        .iter()
        .filter(|t| hidden.contains(&t.number))
        .map(|t| t.entry.clone())
        .collect();

    // Each edit replaces exactly one hidden TrackEntry or the Cues, in file order.
    let mut previous_end = 0;
    for edit in &patch.edits {
        let replaced = edit.range();
        let replaced = replaced.start..replaced.end;
        assert!(
            entries.contains(&replaced) || replaced == file.cues,
            "{replaced:?}"
        );
        assert!(
            replaced.start >= previous_end,
            "edits out of order or overlapping"
        );
        previous_end = replaced.end;
    }
    for entry in &entries {
        let edit = patch.edits.iter().find(|e| e.at == entry.start).unwrap();
        assert_void(&edit.bytes);
    }

    // Only bytes inside hidden TrackEntries and the Cues change, and the size never does.
    let mut edited = file.data.clone();
    patch.apply_edits(0, &mut edited);
    assert_eq!(edited.len(), file.data.len());
    let inside = |at: u64| entries.iter().any(|e| e.contains(&at)) || file.cues.contains(&at);
    for (at, (before, after)) in file.data.iter().zip(&edited).enumerate() {
        if before != after {
            assert!(inside(at as u64), "byte {at} changed");
        }
    }

    // Edits laid over any window give the same bytes as over the whole file.
    for chunk in [1, 7, 1000, 4096] {
        let mut windowed = file.data.clone();
        for (index, window) in windowed.chunks_mut(chunk).enumerate() {
            patch.apply_edits((index * chunk) as u64, window);
        }
        assert_eq!(windowed, edited, "windows of {chunk}");
    }

    // Every block of a hidden track is listed, in file order, and nothing else.
    let listed: Vec<_> = patch
        .blocks
        .iter()
        .map(|b| (b.track, b.cluster_at, b.relative))
        .collect();
    let expected: BTreeSet<_> = file
        .blocks
        .iter()
        .filter(|b| hidden.contains(&b.track))
        .map(|b| (b.track, b.cluster_at, b.relative))
        .collect();
    assert_eq!(listed.iter().copied().collect::<BTreeSet<_>>(), expected);
    assert_eq!(listed.len(), expected.len(), "blocks listed twice");
    let offsets: Vec<_> = patch
        .blocks
        .iter()
        .map(|b| b.cluster_at + CLUSTER_HEADER + b.relative)
        .collect();
    assert!(offsets.is_sorted(), "blocks out of file order");

    // Applying the whole patch also turns exactly those blocks' IDs into Void.
    let mut patched = file.data.clone();
    patch.apply(&mut patched);
    let voided: BTreeSet<u64> = file
        .blocks
        .iter()
        .filter(|b| hidden.contains(&b.track))
        .map(|b| b.at)
        .collect();
    for (at, (before, after)) in edited.iter().zip(&patched).enumerate() {
        if voided.contains(&(at as u64)) {
            assert_eq!(*after, VOID, "block at {at}");
        } else {
            assert_eq!(before, after, "byte {at}");
        }
    }

    // The patched file reads as the original without the hidden tracks and their cues.
    let original = read(&file.data).unwrap();
    let reread = read(&patched).unwrap();
    let kept: Vec<_> = original
        .tracks
        .iter()
        .filter(|t| !hidden.contains(&t.number))
        .cloned()
        .collect();
    assert_eq!(reread.tracks, kept);
    let kept_points: Vec<_> = original
        .cues
        .unwrap()
        .points
        .into_iter()
        .filter(|p| p.positions.iter().all(|q| !hidden.contains(&q.track)))
        .map(|p| (p.time, p.positions))
        .collect();
    let reread_points: Vec<_> = reread
        .cues
        .unwrap()
        .points
        .into_iter()
        .map(|p| (p.time, p.positions))
        .collect();
    assert_eq!(reread_points, kept_points);
    patched
}

/// A Void element: `EC`, a size, then zeros filling exactly `bytes`.
fn assert_void(bytes: &[u8]) {
    assert_eq!(bytes[0], VOID);
    let (size, size_len) = vint(&bytes[1..]);
    assert_eq!(1 + size_len + usize::try_from(size).unwrap(), bytes.len());
    assert!(bytes[1 + size_len..].iter().all(|&b| b == 0));
}

fn subtitle_numbers(file: &GeneratedMkv) -> Vec<u64> {
    file.tracks
        .iter()
        .filter(|t| t.track_type == TRACK_SUBTITLE)
        .map(|t| t.number)
        .collect()
}

/// How the expected hashes were made, outside the worktree (for example in `$TMPDIR`),
/// with the proof scripts `mkv_track_void.py` and `mkv_block_void.py`, which are kept
/// outside this repository, in `<research dir>`:
///
/// 1. `INFINIDYSK_PROOF_FIXTURES=<dir> cargo test -p infinidysk-core --test track_filter
///    -- --ignored` writes `a.mkv` and `b.mkv` to `<dir>`; `shasum -a 256` of each is the
///    fixture hash.
/// 2. For each: `cp a.mkv a-patched.mkv`, then
///    `python3 -I <research dir>/mkv_track_void.py a-patched.mkv --write`.
/// 3. Then `python3 -I -c "import runpy, sys; d = '<research dir>'; sys.path.insert(0, d);
///    import mkv_track_void; sys.argv = ['mkv_block_void.py', 'a.mkv', 'a-patched.mkv',
///    '--write']; runpy.run_path(d + '/mkv_block_void.py', run_name='__main__')"`.
///    (`-I` drops the script's folder from the import path, and `mkv_block_void.py` looks
///    for its sibling in `/tmp`; importing it first from the research folder avoids both.)
/// 4. `shasum -a 256 a-patched.mkv` is the patched hash.
///
/// The two scripts read language differently, so the fixtures write at most one language
/// element per subtitle track; neither fixture has an English forced track, so the
/// proof's rule (no threshold, no English forced kept) hides the same tracks.
const PROOF: [(&str, &str, &str); 2] = [
    (
        "a",
        "12838053348ad21694ed81f5798736631ed12b93bd642dee9a293bfc7af59622",
        "c9376ef768de2deb7ce6c8eee8c6cf6d5b2ab3106054c32ae84b6e9a17765788",
    ),
    (
        "b",
        "7b2d4c34f261a2c023981c9d150cf362ff6541321cf8e69b69e7c90f469b5d42",
        "1b44b4176715dc62c6fa2db9de7a07652638c19c07b5effc1dcb50e2311be122",
    ),
];

fn proof_fixtures() -> [(&'static str, MkvSpec); 2] {
    [("a", fixture_a()), ("b", fixture_b())]
}

#[test]
fn proof_fixtures_patch_to_the_proof_scripts_bytes() {
    for ((name, spec), (proof_name, fixture_hash, patched_hash)) in
        proof_fixtures().into_iter().zip(PROOF)
    {
        assert_eq!(name, proof_name);
        let file = spec.generate();
        assert_eq!(sha256(&file.data), fixture_hash, "fixture {name}");
        let patch = patch(&file.data).unwrap();
        let subtitles = subtitle_numbers(&file);
        // A keeps its first subtitle track; B its third (`en-GB`).
        let keep = if name == "a" { 3 } else { 5 };
        let hidden: Vec<u64> = subtitles.into_iter().filter(|&n| n != keep).collect();
        let patched = check(&file, &patch, &hidden);
        assert_eq!(sha256(&patched), patched_hash, "patched {name}");
    }
}

/// Writes the proof fixtures for the recipe on [`PROOF`].
#[test]
#[ignore = "writes the proof fixtures to INFINIDYSK_PROOF_FIXTURES"]
fn write_proof_fixtures() {
    let dir = std::env::var("INFINIDYSK_PROOF_FIXTURES").unwrap();
    for (name, spec) in proof_fixtures() {
        std::fs::write(format!("{dir}/{name}.mkv"), spec.generate().data).unwrap();
    }
}

#[test]
fn english_forced_tracks_are_kept() {
    let file = MkvSpec::many_subtitles(34, 1025).generate();
    let track = |n: u64| file.tracks.iter().find(|t| t.number == n).unwrap();
    assert!(!track(3).forced && track(4).forced);
    let patch = patch(&file.data).unwrap();
    let hidden: Vec<u64> = (5..=36).collect();
    let patched = check(&file, &patch, &hidden);
    for kept in [3, 4] {
        let entry = range(&track(kept).entry);
        assert_eq!(patched[entry.clone()], file.data[entry]);
        assert!(patch.blocks.iter().all(|b| b.track != kept));
    }
}

#[test]
fn no_english_subtitle_track_hides_every_subtitle_track() {
    let mut spec = MkvSpec::many_subtitles(10, 1025);
    for (i, subtitle) in spec.subtitles.iter_mut().enumerate() {
        *subtitle = SubtitleSpec::new(Some(OTHER[i]), None, i == 1);
    }
    let file = spec.generate();
    let patch = patch(&file.data).unwrap();
    // Video (1) and audio (2) are kept.
    check(&file, &patch, &(3..=12).collect::<Vec<_>>());
}

#[test]
fn two_entries_with_one_track_number_are_refused() {
    let mut file = MkvSpec::many_subtitles(10, 1025).generate();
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
fn only_more_than_eight_subtitle_tracks_are_patched() {
    let eight = MkvSpec::many_subtitles(8, 1025).generate();
    assert_eq!(
        patch(&eight.data),
        Err(NoPatch::FewSubtitles { subtitles: 8 })
    );
    let nine = MkvSpec::many_subtitles(9, 1025).generate();
    let patch = patch(&nine.data).unwrap();
    check(&nine, &patch, &(5..=11).collect::<Vec<_>>());
}

#[test]
fn all_english_hides_nothing() {
    let mut spec = MkvSpec::many_subtitles(12, 1025);
    for (i, subtitle) in spec.subtitles.iter_mut().enumerate() {
        *subtitle = if i == 0 {
            SubtitleSpec::new(Some("eng"), None, false)
        } else {
            SubtitleSpec::new(None, Some(if i % 2 == 0 { "en" } else { "EN-us" }), true)
        };
    }
    assert_eq!(patch(&spec.generate().data), Err(NoPatch::NothingHidden));
}

#[test]
fn subtitles_not_cued() {
    let spec = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(34, 1025)
    };
    let file = spec.generate();
    let frames = file.tracks.iter().find(|t| t.number == 5).unwrap().frames;
    assert!(frames > 0);
    assert_eq!(
        patch(&file.data),
        Err(NoPatch::CueCountDiffers {
            track: 5,
            cues: 0,
            frames,
        })
    );
}

#[test]
fn no_statistics() {
    let spec = MkvSpec {
        statistics: false,
        ..MkvSpec::many_subtitles(34, 1025)
    };
    assert_eq!(
        patch(&spec.generate().data),
        Err(NoPatch::NoFrameCount { track: 5 })
    );
}

#[test]
fn no_cues() {
    let mut file = MkvSpec::many_subtitles(34, 1025).generate();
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
fn a_cue_without_its_relative_position() {
    let mut file = MkvSpec::many_subtitles(34, 1025).generate();
    let cues = find(&top(&file), CUES);
    let relative = children(&file.data, cues.2, cues.3)
        .into_iter()
        .filter(|c| c.0 == CUE_POINT)
        .flat_map(|point| children(&file.data, point.2, point.3))
        .filter(|c| c.0 == CUE_TRACK_POSITIONS)
        .map(|positions| children(&file.data, positions.2, positions.3))
        .find(|fields| {
            let track = find(fields, CUE_TRACK);
            uint(&file.data[track.2..track.3]) == 7
        })
        .map(|fields| find(&fields, CUE_RELATIVE_POSITION))
        .unwrap();
    // A Void of the same size in its place: the cue keeps its track and cluster.
    file.data[relative.1] = VOID;
    assert_eq!(
        patch(&file.data),
        Err(NoPatch::NoBlockPosition { track: 7 })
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
fn a_listed_block_of_another_track_is_left_alone() {
    let mut file = MkvSpec::many_subtitles(34, 1025).generate();
    let expected = patch(&file.data).unwrap();
    let moved = *file.blocks.iter().find(|b| b.track == 9).unwrap();
    // Its Block now names track 1; the Cues still say track 9 is there.
    let at = usize::try_from(moved.at).unwrap();
    let group = children(&file.data, at, at + 1)[0];
    assert_eq!(group.0, BLOCK_GROUP);
    let block = find(&children(&file.data, group.2, group.3), BLOCK);
    assert_eq!(vint(&file.data[block.2..]), (9, 1));
    file.data[block.2] = 0x81;

    let patch = patch(&file.data).unwrap();
    assert_eq!(patch, expected);
    let mut patched = file.data.clone();
    patch.apply(&mut patched);
    assert_eq!(patched[at], 0xA0);
    for other in file
        .blocks
        .iter()
        .filter(|b| b.track >= 5 && b.at != moved.at)
    {
        assert_eq!(patched[usize::try_from(other.at).unwrap()], VOID);
    }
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
    // `apply` parses Cluster headers and blocks from the file it is given.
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
