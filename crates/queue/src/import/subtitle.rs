//! The English SRT of each MKV output, made from the file's own subtitle blocks
//! ([`infinidysk_core::subtitle`]) and read through the job like the rest of the import.
//! A file whose SRT cannot be made gets none; the import goes on as without this step.
//! [`on_request`] runs the same reader over a stored file, after its import.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_core::name::fold;
use infinidysk_core::subtitle::{Reader, Srt, Step, srt_name};
use infinidysk_core::{ByteRange, FileMeta};
use infinidysk_nntp::{Client, Workload};

use super::articles::join_all;
use super::{Job, Output, Progress, Rules, Volume, bare};
use crate::service::elapsed_ms;

/// Why a file gets no SRT when another file in its folder has the SRT's name.
pub const NAME_TAKEN: &str = "another file in its folder has the SRT's name";

/// Whether a playback read is open: an SRT made on request starts no new read while it
/// is. A read already started finishes.
pub type Playing = Arc<dyn Fn() -> bool + Send + Sync>;

/// How often a read held back by [`Playing`] looks again.
const PLAYING_POLL: Duration = Duration::from_millis(250);

/// Why no SRT was made.
#[derive(Debug, thiserror::Error)]
pub enum Unmade {
    /// The reader found none to make, for this reason ([`infinidysk_core::subtitle::NoSrt`]).
    #[error("{0}")]
    Reader(String),
    /// Reading the file failed.
    #[error("{0}")]
    Read(String),
}

/// An SRT made on request, with what it read.
#[derive(Debug)]
pub struct OnRequest {
    pub srt: Srt,
    /// Bytes of the file the reader asked for.
    pub read_bytes: u64,
    /// Rounds of reads the reader took.
    pub rounds: u64,
}

/// The English SRT of the stored file `meta`, named `file`, made as an import makes it but
/// read as [`Workload::Health`], so the segment cache does not keep its articles. No new
/// read starts while `playing` says a playback read is open; one already started
/// finishes. The error is why there is none.
pub async fn on_request(
    client: &Arc<Client>,
    file: &str,
    meta: &FileMeta,
    playing: Playing,
) -> Result<OnRequest, Unmade> {
    let mut job = bare(
        client,
        &Rules::default(),
        None,
        Arc::<Progress>::default(),
        None,
        None,
        false,
    );
    job.workload = Workload::Health;
    let job = Arc::new(job);
    let volume = Arc::new(Volume::of(file.to_owned(), meta));
    // At import the subtitle step finds the file's first article held, as the import read
    // it, and the reader comes back to the head after the index; hold it here too, until
    // the job goes, so it is fetched once.
    let head: Arc<HashSet<String>> = Arc::new(volume.segment_ids(0..1).into_iter().collect());
    let (srt, read_bytes, rounds) = read(&job, &volume, &head, Some(&playing)).await?;
    Ok(OnRequest {
        srt,
        read_bytes,
        rounds,
    })
}

/// Each output's SRT, by output index: `None` for files that get none.
pub(super) async fn make(job: &Arc<Job>, outputs: &[Output]) -> Vec<Option<Vec<u8>>> {
    let wanted = names(outputs);
    if !wanted.contains(&true) {
        return vec![None; outputs.len()];
    }
    // Bodies the job held before this step stay; those it fetches go once read.
    let held: Arc<HashSet<String>> = Arc::new(job.bodies().entries.keys().cloned().collect());
    join_all(outputs.iter().zip(wanted).map(|(output, wanted)| {
        let job = Arc::clone(job);
        let held = Arc::clone(&held);
        // Futures here own what they read, so the volume is made before, for wanted files only.
        let file = wanted.then(|| {
            let file = output.path.join("/");
            let volume = Arc::new(Volume::of(file.clone(), &output.meta));
            (file, volume)
        });
        async move {
            let (file, volume) = file?;
            let started = Instant::now();
            match read(&job, &volume, &held, None).await {
                Ok((srt, read_bytes, rounds)) => {
                    tracing::debug!(
                        target: "infinidysk_queue::import",
                        file,
                        track = srt.track,
                        entries = srt.entries,
                        bytes = srt.text.len(),
                        read_bytes,
                        rounds,
                        elapsed_ms = elapsed_ms(started),
                        "made the file's English SRT from its subtitle blocks"
                    );
                    Some(srt.text.into_bytes())
                }
                Err(error) => {
                    let reason = error.to_string();
                    tracing::debug!(
                        target: "infinidysk_queue::import",
                        file,
                        reason,
                        "no English SRT for the file"
                    );
                    None
                }
            }
        }
    }))
    .await
}

/// Whether each output, by index, gets an SRT: not for files that are not MKV, nor for
/// one whose SRT name another output in its folder has (compared folded), or another
/// MKV's SRT took first.
fn names(outputs: &[Output]) -> Vec<bool> {
    let mut taken: HashSet<String> = outputs.iter().map(|o| fold(&o.path.join("/"))).collect();
    outputs
        .iter()
        .map(|output| {
            let Some((name, parents)) = output.path.split_last() else {
                return false;
            };
            let Some(srt) = srt_name(name) else {
                return false;
            };
            let mut path = parents.to_vec();
            path.push(srt);
            if !taken.insert(fold(&path.join("/"))) {
                tracing::debug!(
                    target: "infinidysk_queue::import",
                    file = output.path.join("/"),
                    reason = NAME_TAKEN,
                    "no English SRT for the file"
                );
                return false;
            }
            true
        })
        .collect()
}

/// Drives the reader over `volume`; the SRT, the bytes read and the rounds, or why
/// there is none. With `playing`, no new read starts while it says a playback read is
/// open.
///
/// The reader reads each block in small rounds, so the articles a round fetched stay
/// with the job until a round no longer touches them, and the rest go at the end: a long
/// track touches thousands, and nothing reads them again.
// ponytail: an encrypted volume names no segments here, so its articles stay held until
// the import ends. Upgrade path: map plaintext ranges to posted ones as `read_chain` does.
async fn read(
    job: &Arc<Job>,
    volume: &Arc<Volume>,
    held: &Arc<HashSet<String>>,
    playing: Option<&Playing>,
) -> Result<(Srt, u64, u64), Unmade> {
    let mut reader = Reader::new(volume.plain_size());
    let mut read = Vec::new();
    let mut read_bytes = 0u64;
    let mut rounds = 0u64;
    // Articles the last round fetched that the job did not hold before this step.
    let mut kept: HashSet<String> = HashSet::new();
    let done = loop {
        match reader.next(&read) {
            Step::Done(done) => break done.map_err(|no| Unmade::Reader(no.to_string())),
            Step::Need(ranges) => {
                rounds += 1;
                read_bytes += ranges.iter().map(|r| r.len()).sum::<u64>();
                let mut touched = HashSet::new();
                let fetched = fetch(job, volume, ranges, held, &mut touched, playing).await;
                forget(job, kept.difference(&touched));
                kept = touched;
                match fetched {
                    Ok(bytes) => read = bytes,
                    Err(error) => break Err(Unmade::Read(error)),
                }
            }
        }
    };
    forget(job, kept.iter());
    done.map(|srt| (srt, read_bytes, rounds))
}

/// The bytes of `ranges`. A range joins the group before it when its first article is one
/// that group's ranges cover, so one article is never fetched twice at once nor let go
/// while another group reads it: groups run concurrently, the ranges of one group one
/// after another. Volumes that name no segments group by `start / article_size`. Puts the
/// articles the ranges touch that are not `held` in `touched`. Each read waits to start
/// while `playing` says a playback read is open.
async fn fetch(
    job: &Arc<Job>,
    volume: &Arc<Volume>,
    mut ranges: Vec<ByteRange>,
    held: &HashSet<String>,
    touched: &mut HashSet<String>,
    playing: Option<&Playing>,
) -> Result<Vec<(u64, Vec<u8>)>, String> {
    ranges.sort_by_key(|r| r.start);
    let article = volume.article_size().max(1);
    let mut groups: Vec<Vec<ByteRange>> = Vec::new();
    // The article ids the last group's ranges cover.
    let mut covered: HashSet<String> = HashSet::new();
    for range in ranges {
        let first = volume.segment_ids(range.start..range.start.saturating_add(1));
        let joins = match (groups.last(), first.first()) {
            (None, _) => false,
            (Some(_), Some(id)) => covered.contains(id),
            (Some(group), None) => group[0].start / article == range.start / article,
        };
        if !joins {
            covered.clear();
            groups.push(Vec::new());
        }
        let ids = volume.segment_ids(range.start..range.end);
        touched.extend(ids.iter().filter(|id| !held.contains(*id)).cloned());
        covered.extend(ids);
        if let Some(group) = groups.last_mut() {
            group.push(range);
        }
    }
    let groups = join_all(groups.into_iter().map(|group| {
        let (job, volume) = (Arc::clone(job), Arc::clone(volume));
        let playing = playing.cloned();
        async move {
            let mut out = Vec::with_capacity(group.len());
            let mut failed = None;
            for range in &group {
                if let Some(playing) = &playing {
                    while playing() {
                        tokio::time::sleep(PLAYING_POLL).await;
                    }
                }
                match volume.read(&job, range.start, range.len()).await {
                    Ok(bytes) if bytes.len() as u64 == range.len() => {
                        out.push((range.start, bytes));
                    }
                    Ok(bytes) => {
                        failed = Some(format!(
                            "read {} of {} bytes at offset {}",
                            bytes.len(),
                            range.len(),
                            range.start
                        ));
                        break;
                    }
                    Err(error) => {
                        failed = Some(format!("reading offset {} failed: {error}", range.start));
                        break;
                    }
                }
            }
            failed.map_or(Ok(out), Err)
        }
    }))
    .await;
    let mut read = Vec::new();
    for group in groups {
        read.extend(group?);
    }
    Ok(read)
}

/// Lets go of the articles `ids`, which this step fetched.
fn forget<'a>(job: &Job, ids: impl Iterator<Item = &'a String>) {
    let mut ids = ids.peekable();
    if ids.peek().is_none() {
        return;
    }
    let mut bodies = job.bodies();
    for id in ids {
        bodies.entries.remove(id);
    }
}
