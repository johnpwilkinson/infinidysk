//! The SRT reader against generated files whose content is recorded.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::ops::Range;

use infinidysk_core::ByteRange;
use infinidysk_core::subtitle::{NoSrt, Reader, Srt, Step};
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
    assert_eq!(srt.text, file.srt(track));
    let mut allowed = file.index_reads();
    allowed.extend(block_ranges(&file, track));
    assert_within(&log, &allowed);
    srt
}

/// Reads `spec`'s file, expects `reason`, and that no block was read.
fn refuses(spec: &MkvSpec, reason: &NoSrt) {
    let file = spec.generate();
    let (srt, log) = read(&file.data);
    assert_eq!(srt.as_ref().err(), Some(reason));
    assert_within(&log, &file.index_reads());
}

#[test]
fn the_english_track_among_others_becomes_the_srt() {
    let srt = chooses(
        &MkvSpec::text_subtitles(vec![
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
fn english_is_eng_or_an_en_tag_in_any_case() {
    chooses(
        &MkvSpec::text_subtitles(vec![
            SubtitleSpec::new(Some("ger"), None, false),
            SubtitleSpec::new(None, Some("EN"), false),
        ]),
        4,
    );
    chooses(
        &MkvSpec::text_subtitles(vec![
            SubtitleSpec::new(Some("ENG"), None, false),
            SubtitleSpec::new(Some("ger"), None, false),
        ]),
        3,
    );
    // A regional tag is English by its primary subtag; `enm` (Middle English) is not.
    chooses(
        &MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("ger"), Some("en-GB"), false)]),
        3,
    );
    refuses(
        &MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("enm"), false)]),
        &NoSrt::NoEnglishText,
    );
}

#[test]
fn an_en_us_track_gets_its_srt() {
    chooses(
        &MkvSpec::text_subtitles(vec![
            SubtitleSpec::new(Some("ger"), Some("de-DE"), false),
            SubtitleSpec::new(None, Some("en-US"), false),
        ]),
        4,
    );
}

#[test]
fn of_two_english_tracks_the_unforced_one_is_read() {
    chooses(
        &MkvSpec::text_subtitles(vec![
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
        &MkvSpec::text_subtitles(vec![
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
        &MkvSpec::text_subtitles(vec![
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
        &MkvSpec::text_subtitles(vec![
            SubtitleSpec::new(Some("ger"), Some("de"), false),
            SubtitleSpec::new(Some("fre"), Some("fr"), false),
        ]),
        &NoSrt::NoEnglishText,
    );
    refuses(&MkvSpec::text_subtitles(Vec::new()), &NoSrt::NoEnglishText);
}

#[test]
fn english_only_as_images_gets_none() {
    refuses(
        &MkvSpec::text_subtitles(vec![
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
        ..MkvSpec::text_subtitles(vec![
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
        ..MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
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
        ..MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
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
    let file =
        MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)]).generate();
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
        ..MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
    };
    chooses(&spec, 3);
}

#[test]
fn an_encoded_english_track_gets_none_and_reads_no_block() {
    refuses(
        &MkvSpec::text_subtitles(vec![
            SubtitleSpec::new(Some("ger"), Some("de"), false),
            SubtitleSpec::new(Some("eng"), Some("en"), false).encoded(),
        ]),
        &NoSrt::Encoded { track: 4 },
    );
    // Only the chosen track's encoding counts: a forced one passed over may have one.
    chooses(
        &MkvSpec::text_subtitles(vec![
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
        ..MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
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
            ..MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
        },
        3,
    );
}

#[test]
fn blocks_are_found_behind_cluster_sizes_of_mixed_widths() {
    chooses(
        &MkvSpec {
            cluster_size_widths: vec![2, 8, 4, 4, 2],
            ..MkvSpec::text_subtitles(vec![
                SubtitleSpec::new(Some("ger"), Some("de"), false),
                SubtitleSpec::new(Some("eng"), Some("en"), false),
            ])
        },
        4,
    );
}

#[test]
fn block_reads_end_at_the_blocks_end() {
    let spec = MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)]);
    let file = spec.generate();
    // Every English block is short, and another track's block follows it in its Cluster.
    let english: Vec<_> = file.blocks.iter().filter(|b| b.track == 3).collect();
    assert!(english.len() > 6);
    for block in &english {
        assert!(block.len < 100, "{block:?}");
        assert!(
            file.blocks.iter().any(|b| b.track != 3
                && b.cluster_at == block.cluster_at
                && b.at == block.at + block.len),
            "{block:?} is followed by another track's block"
        );
    }
    let (srt, log) = read(&file.data);
    assert_eq!(srt.unwrap().entries, english.len());
    let index = file.index_reads();
    let blocks = block_ranges(&file, 3);
    for range in log
        .iter()
        .filter(|r| !index.iter().any(|a| a.start <= r.start && r.end <= a.end))
    {
        assert!(
            blocks
                .iter()
                .any(|a| a.start <= range.start && range.end <= a.end),
            "{range:?} reads past the end of every English block"
        );
    }
}

/// What reading the blocks of `track` may touch: each block from the earliest place its
/// cue allows (behind the shortest Cluster header, a 4-byte ID and a 1-byte size) to the
/// block's true end, and nothing past it.
fn block_ranges(file: &GeneratedMkv, track: u64) -> Vec<Range<u64>> {
    file.blocks
        .iter()
        .filter(|b| b.track == track)
        .map(|b| b.cluster_at + 5 + b.relative..b.at + b.len)
        .collect()
}

#[test]
fn a_short_cue_alone_in_its_cluster_is_read() {
    // Every Cluster size 3 bytes wide: a 7-byte header, so each block starts 2 bytes into
    // the reader's window, and one English block per Cluster.
    let spec = MkvSpec {
        cluster_size_widths: vec![3],
        ..MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
    };
    let mut file = spec.generate();
    let i = file
        .blocks
        .iter()
        .position(|b| b.track == 3 && b.len >= 15)
        .unwrap();
    let block = file.blocks[i];
    assert_eq!(
        block.at - block.cluster_at - block.relative,
        7,
        "a 7-byte Cluster header"
    );
    assert_eq!(
        file.blocks
            .iter()
            .filter(|b| b.track == 3 && b.cluster_at == block.cluster_at)
            .count(),
        1,
        "the only English block in its Cluster"
    );
    // Make it a 13-byte BlockGroup of track 3: text "No", duration 100, then a Void over
    // the rest of the old block, so the Cluster, the Cues and the Tags stay as written.
    let short = [
        0xA0, 0x8B, 0xA1, 0x86, 0x83, 0, 0, 0, b'N', b'o', 0x9B, 0x81, 100,
    ];
    let at = usize::try_from(block.at).unwrap();
    let rest = usize::try_from(block.len).unwrap() - short.len();
    file.data[at..at + short.len()].copy_from_slice(&short);
    file.data[at + short.len()] = 0xEC;
    file.data[at + short.len() + 1] = 0x80 | u8::try_from(rest - 2).unwrap();
    file.blocks[i].len = short.len() as u64;
    file.blocks[i].payload_start = block.at + 8;
    file.blocks[i].payload_end = block.at + 10;
    file.blocks[i].duration = Some(100);
    assert_eq!(file.blocks[i].len, 13);

    let (srt, log) = read(&file.data);
    let srt = srt.unwrap();
    assert_eq!(srt.track, 3);
    assert_eq!(
        srt.entries,
        file.blocks.iter().filter(|b| b.track == 3).count()
    );
    assert_eq!(srt.text, file.srt(3));
    let mut allowed = file.index_reads();
    allowed.extend(block_ranges(&file, 3));
    assert_within(&log, &allowed);
}
