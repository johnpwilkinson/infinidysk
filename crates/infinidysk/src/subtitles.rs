//! English SRT files made on request, after the import (`english-subtitles-on-request`).
//!
//! With that experiment and `english-subtitles` on, imports make no SRT. A client asks for
//! one item's SRT through the API; it is made in the background by the import's own
//! reader ([`infinidysk_queue::import::on_request`]), one at a time, giving way to
//! playback, and stored with the item, where the listing shows it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use axum::Json;
use axum::extract::Path;
use axum::http::StatusCode;
use infinidysk_core::subtitle::srt_name;
use infinidysk_core::{ItemId, blob};
use infinidysk_db::{Db, Item};
use infinidysk_nntp::Client;
use infinidysk_queue::import::{self, NAME_TAKEN, Playing, Unmade};
use serde::Serialize;
use tokio::sync::Semaphore;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::admin::{Admin, ApiError, Fail};
use crate::config::{ENGLISH_SUBTITLES, ENGLISH_SUBTITLES_ON_REQUEST};
use crate::files::{REPLACED, being_replaced};

const OFF: &str = "SRTs are made on request only while \"English subtitles made on request\" \
                   and \"English subtitles as a separate file\" are on";
const NOT_MKV: &str = "only MKV files get an SRT";

/// What the two subtitle experiments switch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Modes {
    /// Imports make each MKV's SRT.
    pub at_import: bool,
    /// Stored SRTs are listed beside their MKV.
    pub listed: bool,
    /// SRTs are made when asked for through the API.
    pub on_request: bool,
}

impl Modes {
    /// The modes with the experiments `on` says are on. On request needs
    /// `english-subtitles` on, and replaces making SRTs at import.
    pub fn of(on: impl Fn(&str) -> bool) -> Self {
        let listed = on(ENGLISH_SUBTITLES);
        let on_request = listed && on(ENGLISH_SUBTITLES_ON_REQUEST);
        Self {
            at_import: listed && !on_request,
            listed,
            on_request,
        }
    }
}

/// Where an item's SRT stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
#[schema(as = SubtitleState)]
pub enum State {
    /// Stored with the item; `size_bytes` is the SRT's length.
    Stored { size_bytes: u64 },
    /// Asked for, and waiting for its turn or being made.
    Making,
    /// The last request made none, for `reason`. A new request tries again.
    Refused { reason: String },
    /// Never asked for since the server started, and none stored.
    NotAsked,
}

/// A request taken: started now, or one already stored or being made.
#[derive(Debug, PartialEq, Eq)]
pub enum Taken {
    Started,
    Already(State),
}

/// Why a request was not taken.
#[derive(Debug)]
pub enum Refusal {
    NotFound,
    /// The on-request mode is off.
    Off,
    Bad(String),
    Conflict(String),
    Db(infinidysk_db::Error),
}

impl From<infinidysk_db::Error> for Refusal {
    fn from(error: infinidysk_db::Error) -> Self {
        Self::Db(error)
    }
}

impl From<Refusal> for Fail {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotFound => Self::NotFound,
            Refusal::Off => Self::Conflict(OFF.to_owned()),
            Refusal::Bad(reason) => Self::Bad(reason),
            Refusal::Conflict(reason) => Self::Conflict(reason),
            Refusal::Db(error) => error.into(),
        }
    }
}

/// Why an item gets no SRT, by what is wrong with it.
#[derive(Debug, Clone, Copy)]
enum Unfit {
    /// Answered `400`.
    Bad(&'static str),
    /// Answered `409`.
    Conflict(&'static str),
}

impl Unfit {
    const fn reason(self) -> &'static str {
        match self {
            Self::Bad(reason) | Self::Conflict(reason) => reason,
        }
    }
}

impl From<Unfit> for Refusal {
    fn from(unfit: Unfit) -> Self {
        match unfit {
            Unfit::Bad(reason) => Self::Bad(reason.to_owned()),
            Unfit::Conflict(reason) => Self::Conflict(reason.to_owned()),
        }
    }
}

/// A request's state while the server runs; none once its SRT is stored.
#[derive(Debug, Clone)]
enum Asked {
    Making,
    Refused(String),
}

/// SRTs made on request. Requests are kept in memory; one SRT is made at a time.
pub struct Subtitles {
    db: Db,
    client: Arc<Client>,
    /// The playback gate: no new read starts while it is true.
    playing: Playing,
    on_request: bool,
    asked: Mutex<HashMap<ItemId, Asked>>,
    /// The one SRT being made; others wait for it in order.
    turn: Arc<Semaphore>,
}

impl Subtitles {
    pub fn new(db: Db, client: Arc<Client>, playing: Playing, on_request: bool) -> Self {
        Self {
            db,
            client,
            playing,
            on_request,
            asked: Mutex::default(),
            turn: Arc::new(Semaphore::new(1)),
        }
    }

    fn asked(&self) -> std::sync::MutexGuard<'_, HashMap<ItemId, Asked>> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks for item `id`'s SRT. A taken request is made in the background.
    pub async fn request(self: &Arc<Self>, id: ItemId) -> Result<Taken, Refusal> {
        let item = self.db.item(id).await?.ok_or(Refusal::NotFound)?;
        if !self.on_request {
            return Err(Refusal::Off);
        }
        if let Some(stored) = self.db.subtitle(id).await? {
            return Ok(Taken::Already(State::Stored {
                size_bytes: stored.size,
            }));
        }
        if matches!(self.asked().get(&id), Some(Asked::Making)) {
            return Ok(Taken::Already(State::Making));
        }
        if let Some(unfit) = self.check(&item).await? {
            let refused = || Asked::Refused(unfit.reason().to_owned());
            // A make started meanwhile keeps its state.
            self.asked()
                .entry(id)
                .and_modify(|asked| {
                    if !matches!(asked, Asked::Making) {
                        *asked = refused();
                    }
                })
                .or_insert_with(refused);
            return Err(unfit.into());
        }
        {
            let mut asked = self.asked();
            if matches!(asked.get(&id), Some(Asked::Making)) {
                return Ok(Taken::Already(State::Making));
            }
            asked.insert(id, Asked::Making);
        }
        tokio::spawn(Arc::clone(self).make(id));
        Ok(Taken::Started)
    }

    /// Why `item` gets no SRT, if it does not.
    async fn check(&self, item: &Item) -> Result<Option<Unfit>, infinidysk_db::Error> {
        let srt = srt_name(&item.name).filter(|_| item.meta_blob.is_some());
        let Some(srt) = srt else {
            return Ok(Some(Unfit::Bad(NOT_MKV)));
        };
        if being_replaced(item) {
            return Ok(Some(Unfit::Conflict(REPLACED)));
        }
        if let Some(parent) = item.parent
            && self.db.has_child_named(parent, &srt).await?
        {
            return Ok(Some(Unfit::Conflict(NAME_TAKEN)));
        }
        Ok(None)
    }

    /// Where item `id`'s SRT stands, whatever the modes.
    pub async fn state(&self, id: ItemId) -> Result<State, Refusal> {
        // Read before the database: a make that stores and lets go of its entry in
        // between is then seen stored.
        let asked = self.asked().get(&id).cloned();
        if self.db.item(id).await?.is_none() {
            return Err(Refusal::NotFound);
        }
        if let Some(stored) = self.db.subtitle(id).await? {
            return Ok(State::Stored {
                size_bytes: stored.size,
            });
        }
        Ok(match asked {
            Some(Asked::Making) => State::Making,
            Some(Asked::Refused(reason)) => State::Refused { reason },
            None => State::NotAsked,
        })
    }

    /// Makes item `id`'s SRT in its turn, stores it, and logs the outcome.
    async fn make(self: Arc<Self>, id: ItemId) {
        // The semaphore is never closed, so this waits for the turn and gets it.
        let _turn = Arc::clone(&self.turn).acquire_owned().await;
        let outcome = self.make_one(id).await;
        let mut asked = self.asked();
        match outcome {
            Ok(()) => {
                asked.remove(&id);
            }
            Err(reason) => {
                asked.insert(id, Asked::Refused(reason));
            }
        }
    }

    /// `Ok` when the SRT is stored, or there is nothing left to do; otherwise why there
    /// is no SRT. Every outcome is logged here once: what leaves no SRT by design at
    /// `info`, read failures and server faults at `warn`. A server fault's error goes only
    /// to the log.
    async fn make_one(&self, id: ItemId) -> Result<(), String> {
        let started = Instant::now();
        let refused = |file: Option<&str>, reason: String| {
            tracing::info!(
                target: "infinidysk::subtitles",
                item = %id,
                file,
                reason,
                "no English SRT made on request"
            );
            reason
        };
        let failed = |file: Option<&str>, reason: String| {
            tracing::warn!(
                target: "infinidysk::subtitles",
                item = %id,
                file,
                reason,
                "no English SRT made on request"
            );
            reason
        };
        let fault = |file: Option<&str>, what: &str, error: &dyn std::fmt::Display| {
            failed(file, format!("{what}: {error}"));
            format!("{what}; see the log")
        };
        let item = match self.db.item(id).await {
            Ok(Some(item)) => item,
            Ok(None) => {
                refused(None, "the file is gone".to_owned());
                return Ok(());
            }
            Err(error) => return Err(fault(None, "reading the file failed", &error)),
        };
        let file = item.path.as_str();
        match self.db.subtitle(id).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                refused(Some(file), "the file has an SRT already".to_owned());
                return Ok(());
            }
            Err(error) => return Err(fault(Some(file), "reading the file failed", &error)),
        }
        // What the request checked may have changed while it waited for its turn.
        match self.check(&item).await {
            Ok(None) => {}
            Ok(Some(unfit)) => return Err(refused(Some(file), unfit.reason().to_owned())),
            Err(error) => return Err(fault(Some(file), "reading the file failed", &error)),
        }
        let meta = match item.meta_blob {
            Some(meta) => self.db.blob(meta).await,
            None => Ok(None),
        };
        let meta = match meta {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                return Err(refused(
                    Some(file),
                    "the file's metadata is gone".to_owned(),
                ));
            }
            Err(error) => {
                return Err(fault(
                    Some(file),
                    "reading the file's metadata failed",
                    &error,
                ));
            }
        };
        let meta = blob::decode_meta(&meta)
            .map_err(|error| fault(Some(file), "the file's metadata is unreadable", &error))?;
        let made = import::on_request(&self.client, file, &meta, Arc::clone(&self.playing))
            .await
            .map_err(|unmade| match unmade {
                Unmade::Reader(reason) => refused(Some(file), reason),
                Unmade::Read(reason) => failed(Some(file), reason),
            })?;
        let text = made.srt.text.into_bytes();
        let size = text.len() as u64;
        let encoded = tokio::task::spawn_blocking(move || blob::encode_subtitle(&text))
            .await
            .map_err(|error| fault(Some(file), "storing the SRT failed", &error))?
            .map_err(|error| fault(Some(file), "storing the SRT failed", &error))?;
        let stored = {
            let _permit = self.db.write_permit().await;
            self.db.store_subtitle(id, &encoded, size).await
        };
        match stored {
            Ok(true) => {
                tracing::info!(
                    target: "infinidysk::subtitles",
                    item = %id,
                    file,
                    track = made.srt.track,
                    entries = made.srt.entries,
                    bytes = size,
                    read_bytes = made.read_bytes,
                    rounds = made.rounds,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "made the file's English SRT on request"
                );
                Ok(())
            }
            Ok(false) => {
                refused(
                    Some(file),
                    "the file is gone or has an SRT already".to_owned(),
                );
                Ok(())
            }
            Err(error) => Err(fault(Some(file), "storing the SRT failed", &error)),
        }
    }
}

/// Asks for the file's English SRT, made from its own subtitle blocks in the background,
/// starting no new read while anything plays, then listed beside it as `<name>.en.srt`.
/// Needs the experiments "English subtitles made on request" and "English subtitles as a
/// separate file" on. Only MKV files get one.
#[utoipa::path(post, path = "/api/v1/files/{id}/subtitle", tag = "files",
    params(("id" = Uuid, Path)),
    responses((status = 202, body = State, description = "Taken: the SRT is being made"),
        (status = 200, body = State, description = "Stored already, or being made"),
        (status = 400, body = ApiError), (status = 404, body = ApiError),
        (status = 409, body = ApiError)))]
pub async fn post_subtitle(
    axum::extract::State(admin): axum::extract::State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<State>), Fail> {
    Ok(answer(admin.subtitles.request(ItemId(id)).await?))
}

/// A taken request's answer: `202` when it started now, `200` with what stands otherwise.
fn answer(taken: Taken) -> (StatusCode, Json<State>) {
    match taken {
        Taken::Started => (StatusCode::ACCEPTED, Json(State::Making)),
        Taken::Already(state) => (StatusCode::OK, Json(state)),
    }
}

/// Where the file's English SRT stands: stored, being made, refused with the reason, or
/// not asked for.
#[utoipa::path(get, path = "/api/v1/files/{id}/subtitle", tag = "files",
    params(("id" = Uuid, Path)),
    responses((status = 200, body = State), (status = 404, body = ApiError)))]
pub async fn get_subtitle(
    axum::extract::State(admin): axum::extract::State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<State>, Fail> {
    Ok(Json(admin.subtitles.state(ItemId(id)).await?))
}

#[cfg(test)]
mod tests;
