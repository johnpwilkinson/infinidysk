//! The SRT reader against generated files whose content is recorded.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::ops::Range;

use infinidysk_core::ByteRange;
use infinidysk_core::subtitle::{NoSrt, Reader, Srt, Step};
use infinidysk_testkit::mkv::CLUSTER_HEADER;
use infinidysk_testkit::{GeneratedMkv, MkvSpec, SubtitleSpec};

/// Serves each range the reader asks for from `data`, and logs it.
fn read(data: &[u8]) -> (Result<Srt, NoSrt>, Vec<ByteRange>) {
    let len = data.len() as u64;
    let mut reader = Reader::new(len);
    let mut log = Vec::new();
    let mut served: Vec<(u64, Vec<u8>)> = Vec::new();
    for _ in 0..10_000 {
        match reader.next(&served) {
            Step::Need(ranges) => {
                assert!(!ranges.is_empty(), "an empty need");
                served = ranges
                    .iter()
                    .map(|r| {
                        assert!(r.start < r.end && r.end <= len, "{r:?} of {len}");
                        let bytes = data
                            [usize::try_from(r.start).unwrap()..usize::try_from(r.end).unwrap()]
                            .to_vec();
                        (r.start, bytes)
                    })
                    .collect();
                log.extend(ranges);
            }
            Step::Done(done) => return (done, log),
        }
    }
    panic!("the reader never finished");
}

/// What the head, Tags and Cues reads may touch: up to the end of the first Cluster's
/// header (the Matroska reader stops there), the Tags and the Cues.
fn index(file: &GeneratedMkv) -> Vec<Range<u64>> {
    let mut ranges = vec![0..file.clusters.start + CLUSTER_HEADER, file.cues.clone()];
    ranges.extend(file.tags.clone());
    ranges
}

/// Each block of `track` from 7 bytes before it to its end, or to 512 bytes past the last
/// place it could start (behind a 12-byte Cluster header) when that is further.
fn windows(file: &GeneratedMkv, track: u64) -> Vec<Range<u64>> {
    file.blocks
        .iter()
        .filter(|b| b.track == track)
        .map(|b| b.at - 7..(b.at + b.len).max(b.cluster_at + CLUSTER_HEADER + b.relative + 512))
        .collect()
}

/// Every range in `log` lies inside one of `allowed`.
fn assert_within(log: &[ByteRange], allowed: &[Range<u64>]) {
    for range in log {
        assert!(
            allowed
                .iter()
                .any(|a| a.start <= range.start && range.end <= a.end),
            "{range:?} read outside the allowed ranges"
        );
    }
}

fn ms(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// The SRT the generator's record gives for `track`.
fn expected(file: &GeneratedMkv, track: u64) -> String {
    let mut blocks: Vec<_> = file.blocks.iter().filter(|b| b.track == track).collect();
    blocks.sort_by_key(|b| (b.time, b.at));
    let mut srt = String::new();
    for (n, block) in blocks.iter().enumerate() {
        let text = std::str::from_utf8(
            &file.data[usize::try_from(block.payload_start).unwrap()
                ..usize::try_from(block.payload_end).unwrap()],
        )
        .unwrap();
        // Block times are in timestamp units; the SRT counts ms.
        let in_ms = |units: u64| units * file.timestamp_scale / 1_000_000;
        let end = block.time + block.duration.unwrap();
        write!(
            srt,
            "{}\n{} --> {}\n{text}\n\n",
            n + 1,
            ms(in_ms(block.time)),
            ms(in_ms(end))
        )
        .unwrap();
    }
    srt
}

fn spec(subtitles: Vec<SubtitleSpec>) -> MkvSpec {
    MkvSpec {
        clusters: 30,
        subtitles,
        text_subtitles: true,
        ..MkvSpec::many_subtitles(0, 1025)
    }
}

/// Reads `spec`'s file and checks that track `track` became its SRT, read only from the
/// head, Tags, Cues and that track's blocks.
fn chooses(spec: &MkvSpec, track: u64) -> Srt {
    let file = spec.generate();
    let (srt, log) = read(&file.data);
    let srt = srt.unwrap();
    assert_eq!(srt.track, track);
    let blocks = file.blocks.iter().filter(|b| b.track == track).count();
    assert!(blocks > 6, "the file has blocks to read");
    assert_eq!(srt.entries, blocks);
    assert_eq!(srt.text, expected(&file, track));
    let mut allowed = index(&file);
    allowed.extend(windows(&file, track));
    assert_within(&log, &allowed);
    srt
}

/// Reads `spec`'s file, expects `reason`, and that no block was read.
fn refuses(spec: &MkvSpec, reason: &NoSrt) {
    let file = spec.generate();
    let (srt, log) = read(&file.data);
    assert_eq!(srt.as_ref().err(), Some(reason));
    assert_within(&log, &index(&file));
}

#[test]
fn the_english_track_among_others_becomes_the_srt() {
    let srt = chooses(
        &spec(vec![
            SubtitleSpec::new(Some("ger"), Some("de"), false),
            SubtitleSpec::new(Some("eng"), Some("en"), false),
            SubtitleSpec::new(Some("fre"), Some("fr"), false),
            SubtitleSpec::new(Some("spa"), None, false),
        ]),
        4,
    );
    assert!(srt.text.starts_with("1\n00:00:"), "{}", srt.text);
}

#[test]
fn english_is_eng_or_en_in_any_case() {
    chooses(
        &spec(vec![
            SubtitleSpec::new(Some("ger"), None, false),
            SubtitleSpec::new(None, Some("EN"), false),
        ]),
        4,
    );
    chooses(
        &spec(vec![
            SubtitleSpec::new(Some("ENG"), None, false),
            SubtitleSpec::new(Some("ger"), None, false),
        ]),
        3,
    );
    // `en-GB` is not one of the two.
    refuses(
        &spec(vec![SubtitleSpec::new(Some("eng"), Some("en-GB"), false)]),
        &NoSrt::NoEnglishText,
    );
}

#[test]
fn of_two_english_tracks_the_unforced_one_is_read() {
    chooses(
        &spec(vec![
            SubtitleSpec::new(Some("eng"), Some("en"), true),
            SubtitleSpec::new(Some("eng"), Some("en"), false),
            SubtitleSpec::new(Some("ger"), Some("de"), false),
        ]),
        4,
    );
}

#[test]
fn forced_and_hearing_impaired_tracks_give_way_to_a_plain_one() {
    chooses(
        &spec(vec![
            SubtitleSpec::new(Some("eng"), Some("en"), true),
            SubtitleSpec::new(Some("eng"), Some("en"), false).hearing_impaired(),
            SubtitleSpec::new(Some("eng"), Some("en"), false),
        ]),
        5,
    );
}

#[test]
fn without_a_plain_english_track_the_first_is_read() {
    chooses(
        &spec(vec![
            SubtitleSpec::new(Some("ger"), Some("de"), false),
            SubtitleSpec::new(Some("eng"), Some("en"), true),
            SubtitleSpec::new(Some("eng"), Some("en"), false).hearing_impaired(),
        ]),
        4,
    );
}

#[test]
fn a_file_without_an_english_text_track_gets_none() {
    refuses(
        &spec(vec![
            SubtitleSpec::new(Some("ger"), Some("de"), false),
            SubtitleSpec::new(Some("fre"), Some("fr"), false),
        ]),
        &NoSrt::NoEnglishText,
    );
    refuses(&spec(Vec::new()), &NoSrt::NoEnglishText);
}

#[test]
fn english_only_as_images_gets_none() {
    refuses(
        &spec(vec![
            SubtitleSpec::new(Some("eng"), Some("en"), false).codec("S_HDMV/PGS"),
            SubtitleSpec::new(Some("ger"), Some("de"), false),
        ]),
        &NoSrt::NoEnglishText,
    );
}

#[test]
fn cues_that_miss_blocks_get_none_and_read_no_block() {
    let spec = MkvSpec {
        uncued_subtitle_clusters: vec![2, 5],
        ..spec(vec![
            SubtitleSpec::new(Some("eng"), Some("en"), false),
            SubtitleSpec::new(Some("ger"), Some("de"), false),
        ])
    };
    let file = spec.generate();
    let all = file.blocks.iter().filter(|b| b.track == 3).count();
    let cued = file
        .blocks
        .iter()
        .filter(|b| b.track == 3 && b.cued)
        .count();
    assert!(cued < all, "the generator left blocks out of the Cues");
    refuses(
        &spec,
        &NoSrt::CuesMissBlocks {
            track: 3,
            cues: cued,
            frames: all as u64,
        },
    );
}

#[test]
fn uncued_subtitles_get_none() {
    let spec = MkvSpec {
        cue_subtitles: false,
        ..spec(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
    };
    let frames = spec
        .generate()
        .blocks
        .iter()
        .filter(|b| b.track == 3)
        .count() as u64;
    refuses(
        &spec,
        &NoSrt::CuesMissBlocks {
            track: 3,
            cues: 0,
            frames,
        },
    );
}

#[test]
fn without_statistics_tags_the_blocks_cannot_be_counted() {
    let spec = MkvSpec {
        statistics: false,
        ..spec(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
    };
    refuses(&spec, &NoSrt::NoFrameCount { track: 3 });
}

#[test]
fn a_file_that_is_not_matroska_gets_none() {
    let (srt, log) = read(b"not a matroska file at all");
    assert!(matches!(srt, Err(NoSrt::NotMatroska(_))), "{srt:?}");
    assert!(log.iter().all(|r| r.start == 0 && r.end <= 12));
}

#[test]
fn a_block_moved_from_where_the_cues_point_gives_none() {
    let file = spec(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)]).generate();
    let block = *file.blocks.iter().find(|b| b.track == 3).unwrap();
    // The block's ID becomes a Void: no candidate is a block of the track.
    let mut data = file.data;
    data[usize::try_from(block.at).unwrap()] = 0xEC;
    let (srt, _) = read(&data);
    assert_eq!(
        srt.err(),
        Some(NoSrt::BlockNotFound {
            cluster: block.cluster_at
        })
    );
}

#[test]
fn a_two_hour_track_is_read_whole() {
    // Its many small Clusters give some subtitle blocks a second, false candidate.
    let spec = MkvSpec {
        clusters: 3600,
        ..spec(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
    };
    chooses(&spec, 3);
}

#[test]
fn an_encoded_english_track_gets_none_and_reads_no_block() {
    refuses(
        &spec(vec![
            SubtitleSpec::new(Some("ger"), Some("de"), false),
            SubtitleSpec::new(Some("eng"), Some("en"), false).encoded(),
        ]),
        &NoSrt::Encoded { track: 4 },
    );
    // Only the chosen track's encoding counts: a forced one passed over may have one.
    chooses(
        &spec(vec![
            SubtitleSpec::new(Some("eng"), Some("en"), true).encoded(),
            SubtitleSpec::new(Some("eng"), Some("en"), false),
        ]),
        4,
    );
}

#[test]
fn times_are_read_in_the_files_timestamp_scale() {
    // 0.1 ms units: a reader that took them as ms would write ten times later.
    let spec = MkvSpec {
        timestamp_scale: 100_000,
        ..spec(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
    };
    let file = spec.generate();
    assert!(file.blocks.iter().any(|b| b.time > 0 && b.time % 10 == 0));
    let srt = chooses(&spec, 3);
    assert!(srt.text.contains(" --> 00:00:"), "{}", srt.text);
}

#[test]
fn blocks_are_found_behind_4_byte_cluster_sizes() {
    chooses(
        &MkvSpec {
            cluster_size_widths: vec![4],
            ..spec(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
        },
        3,
    );
}

#[test]
fn blocks_are_found_behind_cluster_sizes_of_mixed_widths() {
    chooses(
        &MkvSpec {
            cluster_size_widths: vec![2, 8, 4, 4, 2],
            ..spec(vec![
                SubtitleSpec::new(Some("ger"), Some("de"), false),
                SubtitleSpec::new(Some("eng"), Some("en"), false),
            ])
        },
        4,
    );
}
