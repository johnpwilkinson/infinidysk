//! Serves a file's stored track-filter patch over its reader.
//!
//! [`Patched`] sits above the reader, so the memory and disk caches keep the source's
//! bytes. A read that touches no edit and no listed block goes straight to the reader. A
//! read that touches one is staged: the reader fills the layer's own buffer, then a strict
//! side reader decides what the provider has:
//!
//! - An edit's bytes replace only bytes the provider has, decided per segment (per read
//!   window when the segment layout in file offsets is not known). Missing bytes stay as
//!   the reader filled them.
//! - A listed block's ID becomes a Void ID only when the side reader finds its Cluster
//!   header, places the block from it, finds a block of the hidden track there, and the
//!   main read holds the ID byte the side read saw.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, SeekFrom};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use infinidysk_core::FileMeta;
use infinidysk_core::track_filter::{BLOCK_PROBE, CLUSTER_PROBE, HiddenBlock, Patch};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, ReadBuf};

use crate::{Error, Reader};

/// Builds the strict side reader over the same opening as the main reader.
pub(crate) type Build = Arc<dyn Fn() -> Result<Reader, Error> + Send + Sync>;
type Checking = Pin<Box<dyn Future<Output = (Box<Checks>, Vec<u8>)> + Send>>;

const VOID: u8 = 0xEC;
/// A listed block's ID sits after its Cluster's header: a 4-byte ID and a 1- to 8-byte
/// size.
const ID_AFTER: Range<u64> = 5..13;

/// [`AsyncRead`] + [`AsyncSeek`] over a file's reader, with its stored patch applied.
pub struct Patched {
    inner: Reader,
    patch: Arc<Patch>,
    size: u64,
    /// Where the caller reads next. `inner` reads next at the end of the staged bytes,
    /// else here.
    pos: u64,
    /// Patched bytes from file offset `staged_at`, handed out up to `pos`.
    staged: Vec<u8>,
    staged_at: u64,
    /// A buffer for the next staged read, kept between reads.
    scratch: Vec<u8>,
    side: Side,
    /// A seek started and not complete: its target.
    seeking: Option<u64>,
    /// `cluster_at + relative` of each listed block, with its index, sorted.
    bases: Vec<(u64, usize)>,
}

enum Side {
    Idle(Box<Checks>),
    /// A staged window's side checks; they hand the checks and the window back.
    Busy(Checking),
}

/// What a handle learned from its side reader.
struct Checks {
    build: Build,
    meta: Arc<FileMeta>,
    /// Built on the first read that needs it; dropped after a failed read.
    reader: Option<Reader>,
    /// The side reader could not be built; nothing is checked again.
    broken: bool,
    /// Segment starts in file offsets, worked out on first use.
    starts: OnceCell<Option<Vec<u64>>>,
    /// The bytes read at each Cluster's start, up to [`CLUSTER_PROBE`].
    clusters: HashMap<u64, Vec<u8>>,
    /// Each listed block's decision, by index.
    blocks: HashMap<usize, Decision>,
    /// Whether the provider has each segment, by its start.
    present: HashMap<u64, bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    /// Served as the source has it.
    Keep,
    /// The ID at `at` becomes a Void ID where the main read holds `id`.
    Void { at: u64, id: u8 },
}

impl Patched {
    pub(crate) fn new(inner: Reader, patch: Arc<Patch>, meta: Arc<FileMeta>, build: Build) -> Self {
        let mut bases: Vec<(u64, usize)> = patch
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| Some((b.cluster_at.checked_add(b.relative)?, i)))
            .collect();
        bases.sort_unstable();
        Self {
            inner,
            size: meta.size(),
            patch,
            pos: 0,
            staged: Vec::new(),
            staged_at: 0,
            scratch: Vec::new(),
            side: Side::Idle(Box::new(Checks {
                build,
                meta,
                reader: None,
                broken: false,
                starts: OnceCell::new(),
                clusters: HashMap::new(),
                blocks: HashMap::new(),
                present: HashMap::new(),
            })),
            seeking: None,
            bases,
        }
    }

    pub(crate) fn set_end(&mut self, end: u64) {
        self.inner.set_end(end);
    }

    /// Indices of the listed blocks whose ID may lie in `window`.
    fn candidates(&self, window: &Range<u64>) -> impl Iterator<Item = usize> + '_ {
        let from = window.start.saturating_sub(ID_AFTER.end - 1);
        let first = self.bases.partition_point(|&(base, _)| base < from);
        let end = window.end;
        self.bases
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(move |&&(base, _)| base.saturating_add(ID_AFTER.start) < end)
            .map(|&(_, i)| i)
    }

    /// Whether a read of `window` needs staging: it touches an edit, a block not decided
    /// yet, or a block whose ID it may void.
    fn touches(&self, checks: &Checks, window: &Range<u64>) -> bool {
        touches_edit(&self.patch, window)
            || self
                .candidates(window)
                .any(|i| match checks.blocks.get(&i) {
                    None => true,
                    Some(Decision::Keep) => false,
                    Some(Decision::Void { at, .. }) => window.contains(at),
                })
    }

    /// Hands out staged bytes at `pos`; `false` when there are none.
    fn hand_out(&mut self, buf: &mut ReadBuf<'_>) -> bool {
        let Some(from) = self
            .pos
            .checked_sub(self.staged_at)
            .and_then(|from| usize::try_from(from).ok())
            .filter(|&from| from < self.staged.len())
        else {
            return false;
        };
        let n = (self.staged.len() - from).min(buf.remaining());
        buf.put_slice(&self.staged[from..from + n]);
        self.pos += n as u64;
        if from + n == self.staged.len() {
            self.recycle();
        }
        true
    }

    /// Drops the staged bytes, keeping their buffer for the next staged read.
    fn recycle(&mut self) {
        let mut staged = std::mem::take(&mut self.staged);
        staged.clear();
        if staged.capacity() > self.scratch.capacity() {
            self.scratch = staged;
        }
    }

    /// Finishes a started seek: lets an in-flight side check end, so the handle keeps
    /// its side reader and what it learned, then drops staged bytes.
    fn poll_seek(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.seeking.is_none() {
            return Poll::Ready(Ok(()));
        }
        if let Side::Busy(checking) = &mut self.side {
            let (checks, bytes) = ready!(checking.as_mut().poll(cx));
            self.side = Side::Idle(checks);
            self.staged = bytes;
        }
        self.recycle();
        self.pos = ready!(Pin::new(&mut self.inner).poll_complete(cx))?;
        self.seeking = None;
        Poll::Ready(Ok(()))
    }

    fn read_into(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_seek(cx))?;
        loop {
            if self.hand_out(buf) {
                return Poll::Ready(Ok(()));
            }
            if let Side::Busy(checking) = &mut self.side {
                let (checks, bytes) = ready!(checking.as_mut().poll(cx));
                self.side = Side::Idle(checks);
                self.staged = bytes;
                continue;
            }
            let end = self
                .pos
                .saturating_add(buf.remaining() as u64)
                .min(self.size);
            let window = self.pos..end;
            let Side::Idle(checks) = &self.side else {
                continue;
            };
            if window.is_empty() || !self.touches(checks, &window) {
                let before = buf.filled().len();
                ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
                self.pos += (buf.filled().len() - before) as u64;
                return Poll::Ready(Ok(()));
            }

            // Held aside while the main read runs; put back unless the checks start.
            let checks = match std::mem::replace(
                &mut self.side,
                Side::Busy(Box::pin(std::future::pending())),
            ) {
                Side::Idle(checks) => checks,
                busy @ Side::Busy(_) => {
                    self.side = busy;
                    continue;
                }
            };
            let len = usize::try_from(end - self.pos).unwrap_or(usize::MAX);
            let mut bytes = std::mem::take(&mut self.scratch);
            bytes.resize(len, 0);
            let mut read = ReadBuf::new(&mut bytes);
            let polled = Pin::new(&mut self.inner).poll_read(cx, &mut read);
            let n = read.filled().len();
            if !matches!(polled, Poll::Ready(Ok(()))) || n == 0 {
                self.side = Side::Idle(checks);
                self.scratch = bytes;
                return polled;
            }
            bytes.truncate(n);
            let at = self.pos;
            let blocks = self.candidates(&(at..at + n as u64)).collect();
            self.staged_at = at;
            self.side = Side::Busy(Box::pin(checks.settle(
                Arc::clone(&self.patch),
                self.size,
                at,
                bytes,
                blocks,
            )));
        }
    }
}

impl Checks {
    /// Applies the edits and the decided blocks to `bytes`, file bytes from `at`.
    async fn settle(
        mut self: Box<Self>,
        patch: Arc<Patch>,
        size: u64,
        at: u64,
        mut bytes: Vec<u8>,
        blocks: Vec<usize>,
    ) -> (Box<Self>, Vec<u8>) {
        let window = at..at + bytes.len() as u64;
        if touches_edit(&patch, &window) {
            let starts = self
                .starts
                .get_or_init(|| segment_starts(&self.meta))
                .as_deref();
            match starts.map(|starts| pieces(starts, &window)) {
                Some(pieces) => {
                    for (start, piece) in pieces {
                        if !touches_edit(&patch, &piece) {
                            continue;
                        }
                        let present = if let Some(&present) = self.present.get(&start) {
                            present
                        } else {
                            let present = self.has(&piece).await;
                            self.present.insert(start, present);
                            present
                        };
                        if present && let Some(slice) = slice_of(&mut bytes, at, &piece) {
                            patch.apply_edits(piece.start, slice);
                        }
                    }
                }
                None => {
                    if self.has(&window).await {
                        patch.apply_edits(at, &mut bytes);
                    }
                }
            }
        }
        for index in blocks {
            let decision = if let Some(&decision) = self.blocks.get(&index) {
                decision
            } else {
                let Some(block) = patch.blocks.get(index) else {
                    continue;
                };
                let decision = self.decide(block, size).await;
                self.blocks.insert(index, decision);
                decision
            };
            if let Decision::Void { at: id_at, id } = decision
                && let Some(byte) = id_at
                    .checked_sub(at)
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| bytes.get_mut(i))
                && *byte == id
            {
                *byte = VOID;
            }
        }
        (self, bytes)
    }

    /// Whether the provider has every byte of `range`.
    async fn has(&mut self, range: &Range<u64>) -> bool {
        let Ok(len) = usize::try_from(range.end - range.start) else {
            return false;
        };
        self.read_at(range.start, len).await.len() == len
    }

    /// Whether `block` is where the Cues say and a block of its track.
    async fn decide(&mut self, block: &HiddenBlock, size: u64) -> Decision {
        let cached = self
            .clusters
            .get(&block.cluster_at)
            .map(|header| block.block_at(header));
        let at = if let Some(at) = cached {
            at
        } else {
            let len = probe(block.cluster_at, size, CLUSTER_PROBE);
            let header = self.read_at(block.cluster_at, len).await;
            let at = block.block_at(&header);
            self.clusters.insert(block.cluster_at, header);
            at
        };
        let Some(at) = at.filter(|&at| at < size) else {
            return Decision::Keep;
        };
        let bytes = self.read_at(at, probe(at, size, BLOCK_PROBE)).await;
        match bytes.first() {
            Some(&id) if block.is_block(&bytes) => Decision::Void { at, id },
            _ => Decision::Keep,
        }
    }

    /// Up to `len` bytes from `at`, as far as the provider has them.
    async fn read_at(&mut self, at: u64, len: usize) -> Vec<u8> {
        if self.reader.is_none() && !self.broken {
            match (self.build)() {
                Ok(reader) => self.reader = Some(reader),
                Err(error) => {
                    tracing::warn!(
                        reason = %error,
                        "could not open a file's side reader; its track-filter patch is \
                         not applied where the provider's bytes are unchecked"
                    );
                    self.broken = true;
                }
            }
        }
        let Some(reader) = &mut self.reader else {
            return Vec::new();
        };
        reader.set_end(at.saturating_add(len as u64));
        let mut out = vec![0; len];
        let mut got = 0;
        let mut failed = reader.seek(SeekFrom::Start(at)).await.is_err();
        while !failed && got < len {
            match reader.read(&mut out[got..]).await {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => failed = true,
            }
        }
        if failed {
            // A failed read may leave the reader unusable; the next check builds another.
            self.reader = None;
        }
        out.truncate(got);
        out
    }
}

/// Bytes from `at` up to `max`, cut at the end of the file.
fn probe(at: u64, size: u64, max: usize) -> usize {
    usize::try_from(size.saturating_sub(at)).map_or(max, |left| left.min(max))
}

fn touches_edit(patch: &Patch, window: &Range<u64>) -> bool {
    patch.edits.iter().any(|edit| {
        let range = edit.range();
        range.start < window.end && window.start < range.end
    })
}

/// The part of `bytes` (file bytes from `at`) that holds `piece`.
fn slice_of<'a>(bytes: &'a mut [u8], at: u64, piece: &Range<u64>) -> Option<&'a mut [u8]> {
    let start = usize::try_from(piece.start.checked_sub(at)?).ok()?;
    let end = usize::try_from(piece.end.checked_sub(at)?).ok()?;
    bytes.get_mut(start..end)
}

/// Where each segment starts, in file offsets; `None` when segments do not map to file
/// offsets one to one (encrypted members) or their sizes are guesses (untrusted).
fn segment_starts(meta: &FileMeta) -> Option<Vec<u64>> {
    if !meta.segment_lists().iter().all(|s| s.sizes_trusted) {
        return None;
    }
    match meta {
        FileMeta::Nzb(file) => {
            let mut starts = Vec::with_capacity(file.segments.items.len());
            let mut at = 0u64;
            for segment in &file.segments.items {
                if segment.size > 0 {
                    starts.push(at);
                }
                at = at.checked_add(u64::from(segment.size))?;
            }
            Some(starts)
        }
        FileMeta::Multipart(file) if file.crypt.is_none() => {
            let mut starts = Vec::new();
            let mut file_at = 0u64;
            for part in &file.parts {
                let data = part.data.start..part.data.end;
                let mut volume_at = part.offset;
                for segment in &part.segments.items {
                    let end = volume_at.checked_add(u64::from(segment.size))?;
                    let (from, to) = (volume_at.max(data.start), end.min(data.end));
                    if from < to {
                        starts.push(file_at.checked_add(from - data.start)?);
                    }
                    volume_at = end;
                }
                file_at = file_at.checked_add(data.end.saturating_sub(data.start))?;
            }
            Some(starts)
        }
        FileMeta::Multipart(_) | FileMeta::Sliced(_) => None,
    }
}

/// `window` cut at the segment `starts`: each piece with the start of its segment.
fn pieces(starts: &[u64], window: &Range<u64>) -> Vec<(u64, Range<u64>)> {
    let mut out = Vec::new();
    let mut index = starts.partition_point(|&s| s <= window.start);
    let mut segment = index
        .checked_sub(1)
        .and_then(|i| starts.get(i))
        .copied()
        .unwrap_or(0);
    let mut at = window.start;
    while at < window.end {
        let end = starts
            .get(index)
            .copied()
            .map_or(window.end, |next| next.min(window.end));
        out.push((segment, at..end));
        segment = end;
        at = end;
        index += 1;
    }
    out
}

impl AsyncRead for Patched {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().read_into(cx, buf)
    }
}

impl AsyncSeek for Patched {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        let from = this.seeking.unwrap_or(this.pos);
        let target = match position {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(by) => from.checked_add_signed(by),
            SeekFrom::End(by) => this.size.checked_add_signed(by),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid file seek"))?;
        Pin::new(&mut this.inner).start_seek(SeekFrom::Start(target))?;
        this.seeking = Some(target);
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        let this = self.get_mut();
        ready!(this.poll_seek(cx))?;
        Poll::Ready(Ok(this.pos))
    }
}

#[cfg(test)]
mod tests {
    use infinidysk_core::crypt::{Crypt, Key};
    use infinidysk_core::track_filter::{Edit, Mode};
    use infinidysk_core::{ByteRange, FilePart, MultipartFile, NzbFile, Segment, Segments};

    use super::*;

    fn segments(sizes: &[u32]) -> Segments {
        Segments {
            items: sizes
                .iter()
                .map(|&size| Segment {
                    id: String::new(),
                    size,
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        }
    }

    fn part(sizes: &[u32], offset: u64, data: Range<u64>) -> FilePart {
        FilePart {
            segments: segments(sizes),
            offset,
            data: ByteRange {
                start: data.start,
                end: data.end,
            },
            split_after: false,
            proof: None,
        }
    }

    #[test]
    fn nzb_segments_start_at_the_running_sum() {
        let meta = FileMeta::Nzb(NzbFile {
            segments: segments(&[100, 100, 0, 50]),
            proof: None,
        });
        assert_eq!(segment_starts(&meta), Some(vec![0, 100, 200]));
    }

    #[test]
    fn multipart_segments_map_to_file_offsets() {
        // Part 1: volume segments 0..100, 100..200, 200..250; the file takes 37..245.
        // Part 2: segments start at volume offset 100: 100..200, 200..300; the file
        // takes 105..297.
        let parts = vec![
            part(&[100, 100, 50], 0, 37..245),
            part(&[100, 100], 100, 105..297),
        ];
        let meta = FileMeta::Multipart(MultipartFile {
            parts: parts.clone(),
            crypt: None,
        });
        assert_eq!(meta.size(), 208 + 192);
        assert_eq!(segment_starts(&meta), Some(vec![0, 63, 163, 208, 208 + 95]));
        let encrypted = FileMeta::Multipart(MultipartFile {
            parts,
            crypt: Some(Crypt {
                key: Key::Aes256([1; 32]),
                iv: [2; 16],
                size: 100,
            }),
        });
        assert_eq!(segment_starts(&encrypted), None);
    }

    #[test]
    fn windows_split_at_segment_starts() {
        let starts = [0, 100, 200];
        assert_eq!(pieces(&starts, &(10..20)), vec![(0, 10..20)]);
        assert_eq!(
            pieces(&starts, &(90..250)),
            vec![(0, 90..100), (100, 100..200), (200, 200..250)]
        );
        assert_eq!(pieces(&starts, &(100..101)), vec![(100, 100..101)]);
        assert_eq!(pieces(&starts, &(199..200)), vec![(100, 199..200)]);
        assert_eq!(pieces(&starts, &(5..5)), Vec::new());
    }

    fn reader(bytes: Vec<u8>) -> Reader {
        Reader::Memory(std::io::Cursor::new(bytes))
    }

    fn patched(patch: Patch, len: usize) -> Patched {
        let meta = Arc::new(FileMeta::Nzb(NzbFile {
            segments: segments(&[u32::try_from(len).unwrap()]),
            proof: None,
        }));
        Patched::new(
            reader(vec![0; len]),
            Arc::new(patch),
            meta,
            Arc::new(|| Err(Error::Corrupt("no side reader in this test"))),
        )
    }

    #[test]
    fn windows_touch_edits_and_candidate_blocks() {
        let p = patched(
            Patch {
                mode: Mode::Hide,
                hidden: vec![5],
                edits: vec![Edit {
                    at: 10,
                    bytes: vec![1; 5],
                }],
                blocks: vec![HiddenBlock {
                    track: 5,
                    cluster_at: 100,
                    relative: 20,
                }],
            },
            1000,
        );
        let checks = match &p.side {
            Side::Idle(checks) => checks,
            Side::Busy(_) => unreachable!(),
        };
        assert!(!p.touches(checks, &(0..10)));
        assert!(p.touches(checks, &(14..15)));
        assert!(!p.touches(checks, &(15..125)));
        // The block's base is 120; its ID lies in 125..=132.
        assert!(p.touches(checks, &(15..126)));
        assert!(p.touches(checks, &(132..140)));
        assert!(!p.touches(checks, &(133..140)));
        assert_eq!(p.candidates(&(125..126)).collect::<Vec<_>>(), vec![0]);
        assert_eq!(p.candidates(&(0..125)).count(), 0);
    }

    #[tokio::test]
    async fn seeks_on_one_handle_read_the_patched_bytes() {
        let source: Vec<u8> = (0..200u8).collect();
        let patch = Patch {
            mode: Mode::Trim,
            hidden: Vec::new(),
            edits: vec![Edit {
                at: 10,
                bytes: vec![0xFF; 5],
            }],
            blocks: Vec::new(),
        };
        let mut patched = source.clone();
        patch.apply_edits(0, &mut patched);
        let side = source.clone();
        let mut p = Patched::new(
            reader(source.clone()),
            Arc::new(patch),
            Arc::new(FileMeta::Nzb(NzbFile {
                segments: segments(&[200]),
                proof: None,
            })),
            Arc::new(move || Ok(reader(side.clone()))),
        );
        for (at, n) in [(0, 20), (12, 2), (5, 7), (100, 50), (14, 3), (0, 200)] {
            assert_eq!(p.seek(SeekFrom::Start(at)).await.unwrap(), at);
            let at = usize::try_from(at).unwrap();
            let mut got = vec![0; n];
            p.read_exact(&mut got).await.unwrap();
            assert_eq!(got, patched[at..at + n], "{n} at {at}");
        }
        assert_eq!(p.seek(SeekFrom::Current(-191)).await.unwrap(), 9);
        let mut got = [0; 4];
        p.read_exact(&mut got).await.unwrap();
        assert_eq!(got, patched[9..13]);
        assert_eq!(p.seek(SeekFrom::End(-189)).await.unwrap(), 11);
        let mut rest = Vec::new();
        p.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, patched[11..]);
    }

    #[tokio::test]
    async fn without_a_side_reader_the_source_is_served() {
        let mut p = patched(
            Patch {
                mode: Mode::Trim,
                hidden: Vec::new(),
                edits: vec![Edit {
                    at: 10,
                    bytes: vec![1; 5],
                }],
                blocks: Vec::new(),
            },
            100,
        );
        let mut all = Vec::new();
        p.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, vec![0; 100]);
        p.seek(SeekFrom::Start(12)).await.unwrap();
        let mut two = [9; 2];
        p.read_exact(&mut two).await.unwrap();
        assert_eq!(two, [0; 2]);
    }
}
