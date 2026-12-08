//! An English text subtitle track of a Matroska file, read from its own blocks as SRT.
//!
//! [`Reader`] reads what [`mkv::Reader`] reads (the head, Tags and Cues), picks the file's
//! English text subtitle track and reads only that track's blocks, where the Cues point.
//! It renders them as an SRT file. It does no I/O: it asks for byte ranges with
//! [`Step::Need`], and the caller passes their bytes back to [`Reader::next`].
//!
//! Besides the reads of [`mkv::Reader`], it asks for the candidate tracks' `TrackEntry`
//! elements and the `Info` body, both inside the head (usually read already), and for the
//! bytes of each block, from at most 7 bytes before it to its end and never past it. A
//! Cluster header is never read: `CueRelativePosition` counts from the end of a header 5
//! to 12 bytes long, so each block has 8 candidate starts. Each block is read in rounds:
//! a round asks only up to the nearest byte some still-possible start needs next, which
//! lies inside the true block whichever start is true, until one start is left as a whole
//! valid `BlockGroup`. Every block of a Cluster shares its start, so the blocks of one
//! Cluster rule out each other's false starts. Blocks are read in chunks of whole
//! Clusters, every round of a chunk before the next, so a caller can keep what a chunk
//! reads between its rounds.
//!
//! The text is the block's frame; it starts at the cue's time and lasts the block's
//! `BlockDuration`. A file whose Cues do not locate every block of the track gets no SRT.

use std::collections::BTreeMap;
use std::collections::btree_map;
use std::fmt::Write as _;

use crate::ByteRange;
use crate::mkv::{self, Mkv, TRACK_ENTRY, Track, TrackKind, children, cover, element_header, vint};

/// What [`srt_name`] puts in place of `.mkv`.
pub const SRT_SUFFIX: &str = ".en.srt";
const VIDEO_SUFFIX: &str = ".mkv";
const TEXT_CODEC: &str = "S_TEXT/UTF8";

const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const FLAG_HEARING_IMPAIRED: u32 = 0x55AB;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u8 = 0xA0;
const BLOCK: u8 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;

/// Matroska's default: timestamps count milliseconds.
const DEFAULT_SCALE: u64 = 1_000_000;
const NS_PER_MS: u64 = 1_000_000;
/// The shortest Cluster header: a 4-byte ID and a 1-byte size.
const CLUSTER_HEADER_MIN: u64 = 5;
/// Places a block can start for one cue: one per Cluster header length, 5 to 12 bytes.
const CANDIDATES: usize = 8;
/// The shortest `BlockGroup` a text block can be: its ID and size, a `Block` ID and size,
/// a track number, a 2-byte timestamp and flags, and a `BlockDuration` ID and size.
const MIN_BLOCK: usize = 10;
/// Blocks located together, rounded up to whole Clusters.
const CHUNK: usize = 128;
/// `Info` bodies larger than this are refused; real ones are a few hundred bytes.
const INFO_MAX: u64 = 1_000_000;
/// Subtitle blocks longer than this are refused, so a corrupt or false size cannot make
/// the read ask for gigabytes; real ones are under a kilobyte.
const BLOCK_MAX: u64 = 1_000_000;
/// The lacing bits of a block's flags.
const LACING: u8 = 0x06;

/// The name of the SRT file beside video `video`: its stem and [`SRT_SUFFIX`]. `None`
/// unless the name ends in `.mkv` (any case) after a non-empty stem.
#[must_use]
pub fn srt_name(video: &str) -> Option<String> {
    let cut = video.len().checked_sub(VIDEO_SUFFIX.len())?;
    let (stem, suffix) = (video.get(..cut)?, video.get(cut..)?);
    (!stem.is_empty() && suffix.eq_ignore_ascii_case(VIDEO_SUFFIX))
        .then(|| format!("{stem}{SRT_SUFFIX}"))
}

/// An SRT file made from one track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Srt {
    /// `TrackNumber` of the track read.
    pub track: u64,
    /// Entries written: blocks with text.
    pub entries: usize,
    /// The file, with `\n` line endings.
    pub text: String,
}

/// Why a file gets no SRT.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoSrt {
    #[error("not a Matroska file: {0}")]
    NotMatroska(&'static str),
    #[error("the Matroska file could not be read: {0}")]
    Unreadable(mkv::Error),
    #[error("no English text subtitle track (S_TEXT/UTF8, language eng or en, en-US and the like)")]
    NoEnglishText,
    #[error("two TrackEntries share track number {track}, so its blocks cannot be told apart")]
    DuplicateTrackNumber { track: u64 },
    #[error("subtitle track {track} is compressed or encrypted (ContentEncodings)")]
    Encoded { track: u64 },
    #[error("the file has no Cues, so the subtitle blocks cannot be found")]
    NoCues,
    #[error("a cue of track {track} has no CueRelativePosition, so its block cannot be found")]
    NoBlockPosition { track: u64 },
    #[error("track {track} has no NUMBER_OF_FRAMES tag, so its blocks cannot be counted")]
    NoFrameCount { track: u64 },
    #[error("the Cues locate {cues} blocks of track {track} but it has {frames} frames")]
    CuesMissBlocks {
        track: u64,
        cues: usize,
        frames: u64,
    },
    #[error("no Info element before the first Cluster, so the timestamp scale is unknown")]
    NoInfo,
    #[error("no block of the track where a cue of the Cluster at offset {cluster} points")]
    BlockNotFound { cluster: u64 },
    #[error("more than one block could be where a cue of the Cluster at offset {cluster} points")]
    AmbiguousBlock { cluster: u64 },
    #[error("the block at offset {offset} is laced")]
    Laced { offset: u64 },
    #[error("the block at offset {offset} has no BlockDuration")]
    NoDuration { offset: u64 },
    #[error("the subtitle track has no text")]
    NoText,
}

const fn corrupt(offset: u64, reason: &'static str) -> NoSrt {
    NoSrt::Unreadable(mkv::Error::Corrupt { offset, reason })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Call [`Reader::next`] again with the bytes of every one of these ranges, in any
    /// order. They are sorted and do not repeat.
    Need(Vec<ByteRange>),
    Done(Result<Srt, NoSrt>),
}

/// Makes the SRT of one Matroska file of a known size.
#[derive(Debug)]
pub struct Reader {
    file_size: u64,
    head: mkv::Reader,
    /// The range `head` asked for last; `None` before its first step.
    asked: Option<ByteRange>,
    /// Bytes passed in, by their start offset.
    have: BTreeMap<u64, Vec<u8>>,
    phase: Phase,
    /// Set once the head is read; dropped once the blocks are counted.
    mkv: Option<Mkv>,
    track: u64,
    /// `TimestampScale`, ns per timestamp unit.
    scale: u64,
    /// The track's blocks, in file order.
    blocks: Vec<Block>,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Head,
    Choose,
    /// Read `TimestampScale` from this `Info` body.
    Info(ByteRange),
    /// Locate the chunk of blocks that starts at this index.
    Locate(usize),
    Finished,
}

/// One block of the chosen track, where the Cues say it is.
#[derive(Debug, Clone)]
struct Block {
    cluster_at: u64,
    /// `CueTime`, in timestamp units.
    time: u64,
    /// The earliest place the block can start: behind the shortest Cluster header. It
    /// starts `k` bytes later, for `k` in `0..CANDIDATES`.
    start: u64,
    /// The bytes read from `start` on.
    bytes: Vec<u8>,
    /// Bit `k`: the block may still start at `start + k`.
    possible: u8,
    /// Why the last whole candidate was not a usable block, given when none is left.
    refused: Option<NoSrt>,
    /// Once found: its offset, duration and text.
    found: Option<(u64, u64, String)>,
}

/// What one candidate start of a block is, from the bytes read so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// Not a `BlockGroup` of the track.
    Invalid,
    /// Its next check needs the bytes up to this length from its start. A valid block at
    /// this start reaches at least that far.
    Need(usize),
    /// Its headers check out and its whole element, this long, is read.
    Whole(usize),
}

impl Reader {
    #[must_use]
    pub fn new(file_size: u64) -> Self {
        Self {
            file_size,
            head: mkv::Reader::new(file_size),
            asked: None,
            have: BTreeMap::new(),
            phase: Phase::Head,
            mkv: None,
            track: 0,
            scale: DEFAULT_SCALE,
            blocks: Vec::new(),
        }
    }

    /// Continues with `read`: the bytes of the ranges the last [`Step::Need`] asked for,
    /// as `(start offset, bytes)`. The first call passes nothing.
    pub fn next(&mut self, read: &[(u64, Vec<u8>)]) -> Step {
        for (at, bytes) in read {
            match self.have.entry(*at) {
                btree_map::Entry::Occupied(kept) if kept.get().len() >= bytes.len() => {}
                btree_map::Entry::Occupied(mut kept) => {
                    kept.insert(bytes.clone());
                }
                btree_map::Entry::Vacant(slot) => {
                    slot.insert(bytes.clone());
                }
            }
        }
        match self.run() {
            Ok(Ok(srt)) => {
                self.phase = Phase::Finished;
                Step::Done(Ok(srt))
            }
            Ok(Err(mut need)) => {
                need.sort_by_key(|r| (r.start, r.end));
                need.dedup();
                Step::Need(need)
            }
            Err(no) => {
                self.phase = Phase::Finished;
                Step::Done(Err(no))
            }
        }
    }

    /// The SRT, or the ranges still needed.
    fn run(&mut self) -> Result<Result<Srt, Vec<ByteRange>>, NoSrt> {
        loop {
            let need = match self.phase {
                Phase::Finished => return Err(NoSrt::Unreadable(mkv::Error::Finished)),
                Phase::Head => self.read_head()?,
                Phase::Choose => self.choose()?,
                Phase::Info(body) => self.info(body)?,
                Phase::Locate(from) if from >= self.blocks.len() => return self.render().map(Ok),
                Phase::Locate(from) => self.locate(from)?,
            };
            if let Some(need) = need {
                return Ok(Err(need));
            }
        }
    }

    /// Runs [`mkv::Reader`] over the bytes passed in.
    fn read_head(&mut self) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        loop {
            let step = match self.asked {
                None => self.head.next(0, &[]),
                Some(range) => {
                    let Some((at, bytes)) = covering(&self.have, range) else {
                        return Ok(Some(vec![range]));
                    };
                    self.head.next(at, bytes)
                }
            };
            match step {
                Ok(mkv::Step::Need(range)) => self.asked = Some(range),
                Ok(mkv::Step::Done(mkv)) => {
                    self.mkv = Some(mkv);
                    self.phase = Phase::Choose;
                    return Ok(None);
                }
                Err(mkv::Error::NotMatroska(why)) => return Err(NoSrt::NotMatroska(why)),
                Err(error) => return Err(NoSrt::Unreadable(error)),
            }
        }
    }

    /// Picks the track and counts its blocks against its frames.
    fn choose(&mut self) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        let mkv = self
            .mkv
            .take()
            .ok_or(NoSrt::Unreadable(mkv::Error::Finished))?;
        let candidates: Vec<&Track> = mkv.tracks.iter().filter(|t| english_text(t)).collect();
        if candidates.is_empty() {
            return Err(NoSrt::NoEnglishText);
        }
        let missing: Vec<ByteRange> = candidates
            .iter()
            .map(|t| t.entry)
            .filter(|&entry| covering(&self.have, entry).is_none())
            .collect();
        if !missing.is_empty() {
            self.mkv = Some(mkv);
            return Ok(Some(missing));
        }
        let mut flags = Vec::with_capacity(candidates.len());
        for track in &candidates {
            let (at, bytes) = covering(&self.have, track.entry)
                .ok_or_else(|| corrupt(track.entry.start, "TrackEntry not read"))?;
            let entry = cover(track.entry, at, bytes).ok_or_else(|| {
                corrupt(track.entry.start, "bytes passed in do not cover the range")
            })?;
            flags.push(entry_flags(entry, track.entry.start)?);
        }
        let plain = candidates
            .iter()
            .zip(&flags)
            .position(|(t, f)| !t.forced && !f.hearing_impaired);
        let index = plain.unwrap_or(0);
        let track = candidates[index];
        if flags[index].encoded {
            return Err(NoSrt::Encoded {
                track: track.number,
            });
        }
        if mkv
            .tracks
            .iter()
            .filter(|t| t.number == track.number)
            .count()
            > 1
        {
            return Err(NoSrt::DuplicateTrackNumber {
                track: track.number,
            });
        }
        self.track = track.number;
        self.blocks = located(&mkv, track, self.file_size)?;
        let info = mkv.info.ok_or(NoSrt::NoInfo)?;
        if info.len() > INFO_MAX {
            return Err(corrupt(info.start, "Info over its 1 MB read cap"));
        }
        self.phase = Phase::Info(info);
        Ok(None)
    }

    /// Reads `TimestampScale` from the `Info` body `body`.
    fn info(&mut self, body: ByteRange) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        let Some((at, bytes)) = covering(&self.have, body) else {
            return Ok(Some(vec![body]));
        };
        let bytes = cover(body, at, bytes)
            .ok_or_else(|| corrupt(body.start, "bytes passed in do not cover the range"))?;
        self.scale = timestamp_scale(bytes, body.start)?;
        // The head is done with; only block bytes come from here on.
        self.have.clear();
        self.phase = Phase::Locate(0);
        Ok(None)
    }

    /// One round of the chunk of blocks from `from`: takes in the bytes asked for last
    /// round, rules out candidates, and asks for more, or moves to the next chunk.
    fn locate(&mut self, from: usize) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        let to = chunk_end(&self.blocks, from);
        for block in &mut self.blocks[from..to] {
            let held = block.start + block.bytes.len() as u64;
            if let Some(bytes) = self.have.get(&held) {
                block.bytes.extend_from_slice(bytes);
            }
        }
        self.have.clear();
        let chunk = &mut self.blocks[from..to];
        for block in chunk.iter_mut().filter(|b| b.found.is_none()) {
            block.check(self.track, self.file_size);
        }
        // Every block of a Cluster starts behind the same header.
        let mut shared: BTreeMap<u64, u8> = BTreeMap::new();
        for block in chunk.iter() {
            *shared.entry(block.cluster_at).or_insert(u8::MAX) &= block.possible;
        }
        let mut need = Vec::new();
        let mut stuck = None;
        for block in chunk.iter_mut().filter(|b| b.found.is_none()) {
            block.possible &= shared.get(&block.cluster_at).copied().unwrap_or_default();
            match block.next(self.track, self.file_size)? {
                Next::Found => {}
                Next::Read(range) => need.push(range),
                Next::Stuck => stuck = stuck.or(Some(block.cluster_at)),
            }
        }
        if !need.is_empty() {
            return Ok(Some(need));
        }
        if let Some(cluster) = stuck {
            return Err(NoSrt::AmbiguousBlock { cluster });
        }
        self.phase = Phase::Locate(to);
        Ok(None)
    }

    /// The SRT of the blocks found.
    fn render(&mut self) -> Result<Srt, NoSrt> {
        let mut entries = Vec::with_capacity(self.blocks.len());
        for block in &mut self.blocks {
            let Some((offset, duration, text)) = block.found.take() else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            entries.push(SrtEntry {
                start_ns: block.time.saturating_mul(self.scale),
                end_ns: block
                    .time
                    .saturating_add(duration)
                    .saturating_mul(self.scale),
                offset,
                text,
            });
        }
        if entries.is_empty() {
            return Err(NoSrt::NoText);
        }
        Ok(render(self.track, entries))
    }
}

/// What a block does after a round's checks.
enum Next {
    Found,
    /// Read this range, which lies inside the block whichever candidate is true.
    Read(ByteRange),
    /// More than one candidate is left, and reading on could pass the true one's end.
    Stuck,
}

impl Block {
    /// Rules out the candidates the bytes read so far show are no block of `track`.
    fn check(&mut self, track: u64, file_size: u64) {
        for k in 0..CANDIDATES {
            if self.possible & (1 << k) == 0 {
                continue;
            }
            let at = self.start + k as u64;
            let ok = match probe(self.bytes.get(k..).unwrap_or_default(), track) {
                Probe::Invalid => false,
                Probe::Need(n) => at.saturating_add(n as u64) <= file_size,
                Probe::Whole(len) => {
                    let element = self.bytes.get(k..k + len).unwrap_or_default();
                    match frame(element, at) {
                        Ok(_) => true,
                        Err(no) => {
                            self.refused = Some(no);
                            false
                        }
                    }
                }
            };
            if !ok {
                self.possible &= !(1 << k);
            }
        }
    }

    /// Settles the block once one whole candidate is left, or says what to read next:
    /// up to the nearest byte a candidate still needs, unless that passes the end of a
    /// whole candidate, which might be the true block.
    fn next(&mut self, track: u64, file_size: u64) -> Result<Next, NoSrt> {
        if self.possible == 0 {
            return Err(self.refused.take().unwrap_or(NoSrt::BlockNotFound {
                cluster: self.cluster_at,
            }));
        }
        // The whole candidate that ends first, as (start index, length), and how many.
        let mut whole: Option<(usize, usize)> = None;
        let mut wholes = 0;
        let mut need: Option<u64> = None;
        for k in (0..CANDIDATES).filter(|&k| self.possible & (1 << k) != 0) {
            let at = self.start + k as u64;
            match probe(self.bytes.get(k..).unwrap_or_default(), track) {
                Probe::Whole(len) => {
                    wholes += 1;
                    if whole.is_none_or(|(j, l)| k + len < j + l) {
                        whole = Some((k, len));
                    }
                }
                Probe::Need(n) => {
                    let end = at.saturating_add(n as u64).min(file_size);
                    need = Some(need.map_or(end, |e| e.min(end)));
                }
                Probe::Invalid => {}
            }
        }
        if let (Some((k, len)), None, 1) = (whole, need, wholes) {
            let at = self.start + k as u64;
            let element = self.bytes.get(k..k + len).unwrap_or_default();
            let (duration, frame) = frame(element, at)?;
            self.found = Some((at, duration, clean(frame)));
            self.bytes = Vec::new();
            return Ok(Next::Found);
        }
        let held = self.start + self.bytes.len() as u64;
        let cap = whole.map(|(k, len)| self.start + (k + len) as u64);
        match (need, cap) {
            (Some(end), Some(cap)) if end > cap => Ok(Next::Stuck),
            (Some(end), _) if end > held => Ok(Next::Read(ByteRange { start: held, end })),
            _ => Ok(Next::Stuck),
        }
    }
}

/// The end of the chunk of blocks from `from`: [`CHUNK`] blocks, then on to the end of
/// the last one's Cluster.
fn chunk_end(blocks: &[Block], from: usize) -> usize {
    let mut to = from.saturating_add(CHUNK).min(blocks.len());
    while let (Some(last), Some(next)) = (
        to.checked_sub(1).and_then(|i| blocks.get(i)),
        blocks.get(to),
    ) {
        if last.cluster_at != next.cluster_at {
            break;
        }
        to += 1;
    }
    to
}

/// An SRT entry before numbering.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SrtEntry {
    start_ns: u64,
    end_ns: u64,
    /// The block's file offset, which orders entries that start together.
    offset: u64,
    text: String,
}

/// The SRT of `entries`, in time order, numbered from 1.
fn render(track: u64, mut entries: Vec<SrtEntry>) -> Srt {
    entries.sort_by_key(|e| (e.start_ns, e.offset));
    let mut text = String::new();
    for (n, entry) in entries.iter().enumerate() {
        let _ = write!(
            text,
            "{}\n{} --> {}\n{}\n\n",
            n + 1,
            timestamp(entry.start_ns / NS_PER_MS),
            timestamp(entry.end_ns / NS_PER_MS),
            entry.text
        );
    }
    Srt {
        track,
        entries: entries.len(),
        text,
    }
}

/// `ms` as SRT writes it: `HH:MM:SS,mmm`.
fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// A frame's text as an SRT entry holds it: UTF-8 (invalid bytes replaced), `\n` line
/// endings, trailing whitespace trimmed, blank lines dropped (one would end the entry).
fn clean(frame: &[u8]) -> String {
    let text = String::from_utf8_lossy(frame);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.split('\n')
        .map(|line| line.trim_end_matches(|c: char| c.is_whitespace() || c == '\0'))
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `track` is an English text subtitle track: its language (`LanguageBCP47`
/// when present, else `Language`) is `eng`, or a BCP 47 tag whose primary subtag is
/// `en` (`en`, `en-US`, `en-GB`).
fn english_text(track: &Track) -> bool {
    let primary = track.language.split('-').next().unwrap_or_default();
    track.kind == TrackKind::Subtitle
        && track.codec == TEXT_CODEC
        && (track.language.eq_ignore_ascii_case("eng") || primary.eq_ignore_ascii_case("en"))
}

/// What a `TrackEntry` says beyond [`Track`].
struct EntryFlags {
    hearing_impaired: bool,
    /// Has `ContentEncodings`: compressed or encrypted blocks.
    encoded: bool,
}

/// Reads `FlagHearingImpaired` and `ContentEncodings` from the whole `TrackEntry` `bytes`.
fn entry_flags(bytes: &[u8], at: u64) -> Result<EntryFlags, NoSrt> {
    let (id, len, _) = element_header(bytes).map_err(|_| corrupt(at, "bad TrackEntry header"))?;
    if id != TRACK_ENTRY {
        return Err(corrupt(at, "no TrackEntry where the Tracks put one"));
    }
    let mut flags = EntryFlags {
        hearing_impaired: false,
        encoded: false,
    };
    let body = bytes.get(len..).unwrap_or_default();
    for child in children(body, at.saturating_add(len as u64)) {
        let child = child.map_err(NoSrt::Unreadable)?;
        match child.id {
            FLAG_HEARING_IMPAIRED => {
                flags.hearing_impaired = child.uint().map_err(NoSrt::Unreadable)? != 0;
            }
            CONTENT_ENCODINGS => flags.encoded = true,
            _ => {}
        }
    }
    Ok(flags)
}

/// `TimestampScale` from the `Info` body `bytes`.
fn timestamp_scale(bytes: &[u8], at: u64) -> Result<u64, NoSrt> {
    let mut scale = DEFAULT_SCALE;
    for child in children(bytes, at) {
        let child = child.map_err(NoSrt::Unreadable)?;
        if child.id == TIMESTAMP_SCALE {
            scale = child.uint_or(DEFAULT_SCALE).map_err(NoSrt::Unreadable)?;
        }
    }
    if scale == 0 {
        return Err(corrupt(at, "TimestampScale 0"));
    }
    Ok(scale)
}

/// Every block of `track`, from its cues, once they are known to cover all its frames.
fn located(mkv: &Mkv, track: &Track, file_size: u64) -> Result<Vec<Block>, NoSrt> {
    let number = track.number;
    let cues = mkv.cues.as_ref().ok_or(NoSrt::NoCues)?;
    let mut positions: BTreeMap<(u64, u64), u64> = BTreeMap::new();
    for point in &cues.points {
        for position in point.positions.iter().filter(|p| p.track == number) {
            let relative = position
                .relative
                .ok_or(NoSrt::NoBlockPosition { track: number })?;
            positions
                .entry((position.cluster_at, relative))
                .and_modify(|time| *time = (*time).min(point.time))
                .or_insert(point.time);
        }
    }
    let frames = track
        .uid
        .and_then(|uid| mkv.frames.get(&uid))
        .copied()
        .ok_or(NoSrt::NoFrameCount { track: number })?;
    if positions.len() as u64 != frames {
        return Err(NoSrt::CuesMissBlocks {
            track: number,
            cues: positions.len(),
            frames,
        });
    }
    positions
        .into_iter()
        .map(|((cluster_at, relative), time)| {
            let start = cluster_at
                .checked_add(CLUSTER_HEADER_MIN)
                .and_then(|at| at.checked_add(relative))
                .filter(|&start| start < file_size)
                .ok_or(NoSrt::BlockNotFound {
                    cluster: cluster_at,
                })?;
            Ok(Block {
                cluster_at,
                time,
                start,
                bytes: Vec::new(),
                possible: u8::MAX,
                refused: None,
                found: None,
            })
        })
        .collect()
}

/// What the `BlockGroup` of `track` that may start `b`, the bytes read from that start,
/// is so far: a known-size `BlockGroup` of at most [`BLOCK_MAX`] bytes whose first child
/// is a known-size `Block` of `track` inside it. A `SimpleBlock` has no `BlockDuration`,
/// so it is never one. Each check runs as soon as its bytes are read. A start that needs
/// more asks for the bytes up to its next check, and at least [`MIN_BLOCK`]: each
/// [`Probe::Need`] lies inside any valid block at this start.
fn probe(b: &[u8], track: u64) -> Probe {
    let need = |n: usize| (b.len() < n).then_some(Probe::Need(n.max(MIN_BLOCK)));
    let size_len = |first: u8| (first != 0).then(|| first.leading_zeros() as usize + 1);
    if let Some(need) = need(1) {
        return need;
    }
    if b[0] != BLOCK_GROUP {
        return Probe::Invalid;
    }
    if let Some(need) = need(2) {
        return need;
    }
    let Some(len) = size_len(b[1]) else {
        return Probe::Invalid;
    };
    if let Some(need) = need(1 + len) {
        return need;
    }
    let Ok((_, header, Some(size))) = element_header(b) else {
        return Probe::Invalid;
    };
    let Some(total) = usize::try_from(size)
        .ok()
        .filter(|_| size <= BLOCK_MAX)
        .and_then(|size| size.checked_add(header))
        .filter(|&total| total >= MIN_BLOCK)
    else {
        return Probe::Invalid;
    };
    // The Block, first in the group.
    if let Some(need) = need(header + 1) {
        return need;
    }
    if b[header] != BLOCK {
        return Probe::Invalid;
    }
    if let Some(need) = need(header + 2) {
        return need;
    }
    let Some(len) = size_len(b[header + 1]) else {
        return Probe::Invalid;
    };
    if let Some(need) = need(header + 1 + len) {
        return need;
    }
    let Ok((_, child_header, Some(child_size))) = element_header(&b[header..]) else {
        return Probe::Invalid;
    };
    let body = header + child_header;
    let fits = usize::try_from(child_size)
        .ok()
        .and_then(|size| body.checked_add(size))
        .is_some_and(|end| end <= total);
    if !fits {
        return Probe::Invalid;
    }
    // Its track number, then a 2-byte timestamp and flags.
    if let Some(need) = need(body + 1) {
        return need;
    }
    let Some(len) = size_len(b[body]) else {
        return Probe::Invalid;
    };
    if let Some(need) = need(body + len) {
        return need;
    }
    match vint(&b[body..]) {
        Ok((number, _)) if number == track && child_size >= len as u64 + 3 => {}
        _ => return Probe::Invalid,
    }
    need(total).unwrap_or(Probe::Whole(total))
}

/// The duration and frame of the whole block element `element` at offset `at`.
fn frame(element: &[u8], at: u64) -> Result<(u64, &[u8]), NoSrt> {
    let (id, header, _) = element_header(element).map_err(|_| corrupt(at, "bad block header"))?;
    let body = element.get(header..).unwrap_or_default();
    let (block, duration) = if id == SIMPLE_BLOCK {
        (body, None)
    } else {
        let mut block = None;
        let mut duration = None;
        for child in children(body, at.saturating_add(header as u64)) {
            let child = child.map_err(NoSrt::Unreadable)?;
            match child.id {
                id if id == u32::from(BLOCK) && block.is_none() => block = Some(child.body),
                BLOCK_DURATION => duration = Some(child.uint().map_err(NoSrt::Unreadable)?),
                _ => {}
            }
        }
        (
            block.ok_or_else(|| corrupt(at, "BlockGroup without a Block"))?,
            duration,
        )
    };
    let (_, len) = vint(block).map_err(|_| corrupt(at, "bad block track number"))?;
    let flags = *block
        .get(len + 2)
        .ok_or_else(|| corrupt(at, "block shorter than its header"))?;
    if flags & LACING != 0 {
        return Err(NoSrt::Laced { offset: at });
    }
    let duration = duration.ok_or(NoSrt::NoDuration { offset: at })?;
    Ok((duration, block.get(len + 3..).unwrap_or_default()))
}

/// A buffer passed in that covers `range`, as (its start, its bytes).
fn covering(have: &BTreeMap<u64, Vec<u8>>, range: ByteRange) -> Option<(u64, &[u8])> {
    if range.is_empty() {
        return Some((range.start, &[]));
    }
    have.range(..=range.start)
        .rev()
        .find(|(at, bytes)| at.saturating_add(bytes.len() as u64) >= range.end)
        .map(|(at, bytes)| (*at, bytes.as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_names_replace_mkv_in_any_case() {
        assert_eq!(
            srt_name("Show.S01E01.mkv").as_deref(),
            Some("Show.S01E01.en.srt")
        );
        assert_eq!(srt_name("x.MKV").as_deref(), Some("x.en.srt"));
        assert_eq!(srt_name("x.Mkv").as_deref(), Some("x.en.srt"));
        assert_eq!(srt_name(".mkv"), None);
        assert_eq!(srt_name("x.mp4"), None);
        assert_eq!(srt_name("mkv"), None);
        assert_eq!(srt_name("é.mkv").as_deref(), Some("é.en.srt"));
        assert_eq!(srt_name("xé.mkv.bak"), None);
    }

    #[test]
    fn timestamps_are_hours_minutes_seconds_and_millis() {
        assert_eq!(timestamp(0), "00:00:00,000");
        assert_eq!(timestamp(1), "00:00:00,001");
        assert_eq!(timestamp(61_001), "00:01:01,001");
        assert_eq!(timestamp(3_723_456), "01:02:03,456");
        assert_eq!(timestamp(100 * 3_600_000), "100:00:00,000");
    }

    #[test]
    fn text_keeps_lines_and_drops_blank_ones() {
        assert_eq!(clean(b"one\r\ntwo"), "one\ntwo");
        assert_eq!(clean(b"one\rtwo"), "one\ntwo");
        assert_eq!(clean(b"one  \n\n   \ntwo\t"), "one\ntwo");
        assert_eq!(clean(b"  indented"), "  indented");
        assert_eq!(clean(b"line\0\0"), "line");
        assert_eq!(clean(b"\n \r\n"), "");
        assert_eq!(clean(b"caf\xC3\xA9 \xFF"), "caf\u{e9} \u{fffd}");
    }

    #[test]
    fn entries_render_in_time_order_numbered_from_one() {
        let entry = |start_ms: u64, end_ms: u64, offset, text: &str| SrtEntry {
            start_ns: start_ms * NS_PER_MS,
            end_ns: end_ms * NS_PER_MS,
            offset,
            text: text.to_owned(),
        };
        let srt = render(
            3,
            vec![
                entry(5000, 6000, 900, "later"),
                entry(1000, 2500, 700, "second"),
                entry(1000, 1500, 100, "first\nof two lines"),
            ],
        );
        assert_eq!(srt.track, 3);
        assert_eq!(srt.entries, 3);
        assert_eq!(
            srt.text,
            "1\n00:00:01,000 --> 00:00:01,500\nfirst\nof two lines\n\n\
             2\n00:00:01,000 --> 00:00:02,500\nsecond\n\n\
             3\n00:00:05,000 --> 00:00:06,000\nlater\n\n"
        );
    }

    #[test]
    fn a_block_is_probed_header_by_header_up_to_its_end() {
        // BlockGroup of track 5: a Block (track 0x85, timestamp, flags, "hi"), then a
        // BlockDuration.
        let group = [
            0xA0, 0x8B, 0xA1, 0x86, 0x85, 0, 0, 0, b'h', b'i', 0x9B, 0x81, 0x10,
        ];
        assert_eq!(probe(&group, 5), Probe::Whole(13));
        // Each need lies inside the group.
        assert_eq!(probe(&[], 5), Probe::Need(MIN_BLOCK));
        assert_eq!(probe(&group[..3], 5), Probe::Need(MIN_BLOCK));
        assert_eq!(probe(&group[..9], 5), Probe::Need(13));
        assert_eq!(probe(&group[..12], 5), Probe::Need(13));
        // Each check runs on the bytes it has, before MIN_BLOCK of them are read.
        assert_eq!(probe(&[0x83], 5), Probe::Invalid, "no BlockGroup ID");
        assert_eq!(probe(&[0xA0, 0], 5), Probe::Invalid, "no size marker");
        assert_eq!(
            probe(&[0xA0, 0x84], 5),
            Probe::Invalid,
            "shorter than any block"
        );
        assert_eq!(probe(&group[..2], 4), Probe::Need(MIN_BLOCK));
        assert_eq!(probe(&group[..5], 4), Probe::Invalid, "another track");
        assert_eq!(probe(&group, 4), Probe::Invalid, "another track");
        let pad = |mut bytes: Vec<u8>| {
            bytes.resize(16, 0);
            bytes
        };
        // A SimpleBlock has no BlockDuration.
        assert_eq!(
            probe(&pad(vec![0xA3, 0x86, 0x85, 0, 0, 0x80, b'h', b'i']), 5),
            Probe::Invalid
        );
        // BlockDuration first: the Block is not the first child.
        let late = [0xA0, 0x89, 0x9B, 0x81, 0x10, 0xA1, 0x84, 0x85, 0, 0, 0];
        assert_eq!(probe(&late, 5), Probe::Invalid);
        // A Block larger than its group, a group shorter than any block, unknown sizes.
        let big = pad(vec![0xA0, 0x8A, 0xA1, 0x8A, 0x85, 0, 0, 0]);
        assert_eq!(probe(&big, 5), Probe::Invalid);
        assert_eq!(
            probe(&pad(vec![0xA0, 0x84, 0xA1, 0x82, 0x85, 0]), 5),
            Probe::Invalid
        );
        assert_eq!(
            probe(&pad(vec![0xA0, 0xFF, 0xA1, 0x84, 0x85]), 5),
            Probe::Invalid
        );
        // Over the 1 MB read cap: refused before its end is asked for.
        let huge = pad(vec![0xA0, 0x10, 0x0F, 0x42, 0x41, 0xA1, 0x84, 0x85]);
        assert_eq!(probe(&huge, 5), Probe::Invalid);
        let at_cap = pad(vec![
            0xA0, 0x10, 0x0F, 0x42, 0x40, 0xA1, 0x84, 0x85, 0, 0, 0,
        ]);
        assert_eq!(probe(&at_cap, 5), Probe::Need(5 + 1_000_000));
        for bytes in [&[0xEC; 16][..], &[0; 16]] {
            assert_eq!(probe(bytes, 5), Probe::Invalid, "{bytes:x?}");
        }
    }

    #[test]
    fn chunks_end_at_a_clusters_end() {
        let block = |cluster_at| Block {
            cluster_at,
            time: 0,
            start: 0,
            bytes: Vec::new(),
            possible: u8::MAX,
            refused: None,
            found: None,
        };
        let mut blocks: Vec<Block> = (0..CHUNK as u64 - 1).map(block).collect();
        blocks.extend([block(500), block(500), block(500), block(600)]);
        assert_eq!(chunk_end(&blocks, 0), CHUNK + 2);
        assert_eq!(chunk_end(&blocks, CHUNK + 2), CHUNK + 3);
        assert_eq!(chunk_end(&blocks[..3], 0), 3);
    }

    #[test]
    fn a_cue_of_the_track_without_a_relative_position_gives_none() {
        use crate::mkv::{CuePoint, CuePosition, Cues, TrackKind};
        let track = Track {
            number: 3,
            uid: Some(33),
            kind: TrackKind::Subtitle,
            codec: "S_TEXT/UTF8".to_owned(),
            language: "en".to_owned(),
            forced: false,
            default: true,
            entry: ByteRange::default(),
        };
        let position = |track, relative| CuePosition {
            track,
            cluster_at: 1000,
            relative,
        };
        let point = |time, positions| CuePoint {
            time,
            positions,
            range: ByteRange::default(),
        };
        let mkv = |positions: Vec<CuePosition>| Mkv {
            tracks: vec![track.clone()],
            frames: BTreeMap::from([(33, 2)]),
            cues: Some(Cues {
                element: ByteRange::default(),
                body: Vec::new(),
                points: vec![
                    point(0, vec![position(1, None), position(3, Some(10))]),
                    point(2000, positions),
                ],
            }),
            info: None,
            seeks: Vec::new(),
        };
        // Another track's cue without a position does not matter.
        let blocks = located(
            &mkv(vec![position(1, None), position(3, Some(90))]),
            &track,
            1 << 20,
        );
        assert_eq!(blocks.map(|b| b.len()), Ok(2));
        assert_eq!(
            located(&mkv(vec![position(3, None)]), &track, 1 << 20).err(),
            Some(NoSrt::NoBlockPosition { track: 3 })
        );
    }

    #[test]
    fn frames_need_a_duration_and_no_lacing() {
        let group = [
            0xA0, 0x8B, 0xA1, 0x86, 0x85, 0, 0, 0, b'h', b'i', 0x9B, 0x81, 0x10,
        ];
        assert_eq!(frame(&group, 0), Ok((0x10, &b"hi"[..])));
        let laced = [
            0xA0, 0x8B, 0xA1, 0x86, 0x85, 0, 0, 0x02, b'h', b'i', 0x9B, 0x81, 0x10,
        ];
        assert_eq!(frame(&laced, 7), Err(NoSrt::Laced { offset: 7 }));
        let simple = [0xA3, 0x86, 0x85, 0, 0, 0x80, b'h', b'i'];
        assert_eq!(frame(&simple, 9), Err(NoSrt::NoDuration { offset: 9 }));
    }
}
