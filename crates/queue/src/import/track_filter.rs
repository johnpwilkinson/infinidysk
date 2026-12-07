//! The track-filter step of an import, run only with the `track-filter` experiment on: for
//! each video output, reads the Matroska head, Tags and Cues and works out which subtitle
//! tracks to hide. The outcome is stored with the file; serving it is not done here.
//!
//! The step never fails the import. A file that could not be read (a provider failure, a
//! missing article) gets no outcome, so a later sweep can try it again.

use std::sync::Arc;

use infinidysk_core::mkv::{self, Mkv, Reader, Step, TrackKind};
use infinidysk_core::track_filter::{Outcome, SUBTITLE_THRESHOLD};
use infinidysk_core::{ByteRange, media};

use super::articles::join_all;
use super::{Error, Job, Output, Volume, failed};

/// The `EBML` element ID that starts every Matroska file.
const EBML_ID: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];
/// Why a file whose first bytes are not [`EBML_ID`] gets no patch.
const NO_EBML: &str = "no EBML header";

/// Each output's outcome by output index: `None` for a file that is not video and for a
/// video that could not be read.
pub(super) async fn work_out(job: &Arc<Job>, outputs: &[Output]) -> Vec<Option<Outcome>> {
    join_all(outputs.iter().map(|o| {
        let job = Arc::clone(job);
        let video = o.path.last().and_then(|n| media::kind(n)) == Some(media::Kind::Video);
        let file = video.then(|| Volume::of(o.path.join("/"), &o.meta));
        async move { outcome(&job, &file?).await }
    }))
    .await
}

/// The outcome of one video file, logged; `None` when it could not be read.
async fn outcome(job: &Job, file: &Volume) -> Option<Outcome> {
    let name = &file.name;
    let read = match read(job, file).await {
        Ok(read) => read,
        Err(error) => {
            tracing::debug!(
                target: "infinidysk_queue::import",
                file = %name,
                reason = %error,
                "track filter: could not read the file; nothing stored"
            );
            return None;
        }
    };
    let many = read.as_ref().is_ok_and(|mkv| {
        mkv.tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Subtitle)
            .count()
            > SUBTITLE_THRESHOLD
    });
    let result = infinidysk_core::track_filter::work_out(read);
    match &result {
        Ok(patch) => tracing::debug!(
            target: "infinidysk_queue::import",
            file = %name,
            hidden = patch.hidden.len(),
            blocks = patch.blocks.len(),
            "track filter: surplus subtitle tracks hidden"
        ),
        Err(no) if many => tracing::warn!(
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
    Some(result.into())
}

/// What the Matroska reader makes of `file`. The outer error is a read that failed, which
/// says nothing about the file; the inner one is what the reader found wrong with it.
async fn read(job: &Job, file: &Volume) -> Result<Result<Mkv, mkv::Error>, Error> {
    // The first article is held by the job, so this costs no request.
    if file.read(job, 0, 4).await? != EBML_ID {
        return Ok(Err(mkv::Error::NotMatroska(NO_EBML)));
    }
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
