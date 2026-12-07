//! The track-filter step of an import, run only with the `track-filter` experiment on: for
//! each video output, reads the Matroska head, Tags and Cues and works out which subtitle
//! tracks to hide. The outcome is stored with the file; serving it is not done here.
//!
//! The step never fails the import. A file that could not be read (a provider failure, a
//! missing article) is stored with that reason, like any other file with no patch.

use std::sync::Arc;

use infinidysk_core::mkv::{self, Mkv, Reader, Step};
use infinidysk_core::track_filter::{Mode, NoPatch, Outcome};
use infinidysk_core::{ByteRange, media};

use super::articles::join_all;
use super::{Error, Job, Output, Volume, failed};

/// Each output's outcome by output index: `None` for a file that is not video.
pub(super) async fn work_out(job: &Arc<Job>, outputs: &[Output]) -> Vec<Option<Outcome>> {
    join_all(outputs.iter().map(|o| {
        let job = Arc::clone(job);
        let video = o.path.last().and_then(|n| media::kind(n)) == Some(media::Kind::Video);
        let file = video.then(|| Volume::of(o.path.join("/"), &o.meta));
        async move { Some(outcome(&job, &file?).await) }
    }))
    .await
}

/// The outcome of one video file, logged.
async fn outcome(job: &Job, file: &Volume) -> Outcome {
    let name = &file.name;
    let read = match read(job, file).await {
        Ok(read) => read,
        Err(error) => {
            let reason = format!("the file could not be read: {error}");
            tracing::debug!(
                target: "infinidysk_queue::import",
                file = %name,
                reason = %reason,
                "track filter: no subtitle tracks hidden"
            );
            return Outcome::NoPatch { reason };
        }
    };
    // A file read whole that is not left alone for its few subtitle tracks has more than
    // the threshold: a patch was wanted.
    let parsed = read.is_ok();
    let result = infinidysk_core::track_filter::work_out(read, Mode::Hide);
    match &result {
        Ok(patch) => tracing::debug!(
            target: "infinidysk_queue::import",
            file = %name,
            hidden = patch.hidden.len(),
            blocks = patch.blocks.len(),
            "track filter: surplus subtitle tracks hidden"
        ),
        Err(no) if parsed && !matches!(no, NoPatch::FewSubtitles { .. }) => tracing::warn!(
            target: "infinidysk_queue::import",
            file = %name,
            reason = %no,
            "track filter: many subtitle tracks, but none can be hidden"
        ),
        Err(no) => tracing::debug!(
            target: "infinidysk_queue::import",
            file = %name,
            reason = %no,
            "track filter: no subtitle tracks hidden"
        ),
    }
    result.into()
}

/// What the Matroska reader makes of `file`. The outer error is a read that failed, which
/// says nothing about the file; the inner one is what the reader found wrong with it.
async fn read(job: &Job, file: &Volume) -> Result<Result<Mkv, mkv::Error>, Error> {
    // The reader's first range is the EBML header, in the first article the job holds, so
    // a file that is not Matroska costs no request.
    let mut reader = Reader::new(file.plain_size());
    let mut step = reader.next(0, &[]);
    let mut served: Option<ByteRange> = None;
    loop {
        match step {
            Ok(Step::Done(mkv)) => return Ok(Ok(mkv)),
            Err(error) => return Ok(Err(error)),
            Ok(Step::Need(range)) => {
                if served == Some(range) {
                    return Err(failed(format!(
                        "{}: the Matroska reader asked for bytes {}..{} again",
                        file.name, range.start, range.end
                    )));
                }
                // Exactly the range: segments are fetched whole and held by the job anyway.
                let data = file.read(job, range.start, range.len()).await?;
                if (data.len() as u64) < range.len() {
                    return Err(failed(format!(
                        "{}: read {} of bytes {}..{}",
                        file.name,
                        data.len(),
                        range.start,
                        range.end
                    )));
                }
                served = Some(range);
                step = reader.next(range.start, &data);
            }
        }
    }
}
