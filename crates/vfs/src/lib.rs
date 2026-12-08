//! The tree served by `WebDAV` and FUSE alike:
//!
//! - `/content/<category>/<job>/…`: imported files.
//! - `/.ids/a/b/c/d/e/<id>`: every file by id, sharded by the id's first five hex digits.
//! - `/completed-symlinks/<category>/<job>/…`: completed downloads, each file a link to
//!   its `/.ids` path under the mount directory.
//! - `/nzbs/<category>/<file>`: queued NZBs.
//! - `/README`.
//!
//! With [`Vfs::with_subtitles`], a video stored with an SRT file has it beside it as
//! `<stem>.en.srt` in `/content` and `/completed-symlinks`, and as `<id>.en.srt` in `/.ids`.

mod fence;
mod hide;
mod live;
mod patch;
mod reader;
mod scope;
mod session;

use std::collections::HashMap;
use std::hash::RandomState;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use infinidysk_core::name::fold;
use infinidysk_core::subtitle::{SRT_SUFFIX, srt_name};
use infinidysk_core::track_filter::{Outcome, Patch};
use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, blob};
use infinidysk_db::{Db, HealthState, Item, QueueEntry, Subtitle};
use infinidysk_nntp::Client;
use infinidysk_stream::{Budget, Cache, Fault, Gaps};
use uuid::Uuid;

pub use fence::{
    ArmedWrites, Publication, ReadFence, ReadLease, ReadVersion, RetiredWrites, WriteLease, Writers,
};
pub use reader::{PartsReader, Reader};
pub use session::{
    Delivery, FuseOp, FuseOps, Handle, OpInFlight, Origin, PendingOp, PendingRead, ReadStage,
    Request, Session, Sessions, Tracing,
};

/// What the kernel applied to the FUSE mount, read back after tuning; `None` where
/// unreadable.
#[derive(Clone, Debug, Default)]
pub struct Kernel {
    /// The connection's FUSE control directory.
    pub connection: Option<std::path::PathBuf>,
    pub read_ahead_kb: Option<u64>,
    /// Requests the kernel keeps in flight before it queues the rest.
    pub max_background: Option<u32>,
    pub congestion_threshold: Option<u32>,
}

impl Kernel {
    /// Requests the kernel holds that are not answered yet, queued or in our hands.
    #[must_use]
    pub fn waiting(&self) -> Option<u64> {
        let dir = self.connection.as_ref()?;
        std::fs::read_to_string(dir.join("waiting"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Db(#[from] infinidysk_db::Error),
    #[error("stored blob is unreadable")]
    Blob(#[from] blob::Error),
    #[error("stored data is invalid: {0}")]
    Corrupt(&'static str),
}

/// Hex digits of the id prefix that shard `/.ids`.
const SHARD_DEPTH: usize = 5;
const HEX: &[u8; 16] = b"0123456789abcdef";
const README: &str = "\
content             imported files, by category and download
completed-symlinks  completed downloads; each file links to its .ids path
.ids                every file by id
nzbs                queued NZBs, by category
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Root,
    Readme,
    /// `/content` or anything under it.
    Item(Item),
    /// `/.ids` (empty prefix) or one of its shard directories.
    Shard(String),
    /// A file under `/.ids`, named by its id.
    IdFile(Item),
    Nzbs,
    NzbCategory(String),
    Nzb(QueueEntry),
    /// `/completed-symlinks` (`None`) or a directory under it mirroring `/content`.
    Links(Option<Item>),
    /// A file under `/completed-symlinks`, pointing at `target`.
    Link {
        item: Item,
        target: String,
    },
    /// The SRT file stored with a video, in `/content` or `/.ids`. `item` is the video's
    /// item renamed: its name and size are the SRT's, its path the SRT's `/content` path,
    /// and it has no metadata or NZB blob.
    Subtitle {
        item: Item,
        blob: BlobId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
}

impl Node {
    pub fn name(&self) -> String {
        match self {
            Self::Root => String::new(),
            Self::Readme => "README".to_owned(),
            Self::Item(item)
            | Self::Links(Some(item))
            | Self::Link { item, .. }
            | Self::Subtitle { item, .. } => item.name.clone(),
            Self::Shard(prefix) if prefix.is_empty() => ".ids".to_owned(),
            Self::Shard(prefix) => prefix[prefix.len() - 1..].to_owned(),
            Self::IdFile(item) => item.id.to_string(),
            Self::Nzbs => "nzbs".to_owned(),
            Self::NzbCategory(category) => category.clone(),
            Self::Nzb(entry) => entry.file_name.clone(),
            Self::Links(None) => "completed-symlinks".to_owned(),
        }
    }

    pub fn kind(&self) -> Kind {
        match self {
            Self::Item(item) | Self::Links(Some(item)) if item.kind == ItemKind::Directory => {
                Kind::Dir
            }
            Self::Root | Self::Shard(_) | Self::Nzbs | Self::NzbCategory(_) | Self::Links(_) => {
                Kind::Dir
            }
            Self::Link { .. } => Kind::Symlink,
            Self::Readme
            | Self::Item(_)
            | Self::IdFile(_)
            | Self::Nzb(_)
            | Self::Subtitle { .. } => Kind::File,
        }
    }

    /// Bytes a read returns; a link's size is its target's length.
    pub fn size(&self) -> u64 {
        match self {
            Self::Readme => README.len() as u64,
            Self::Item(item) | Self::IdFile(item) | Self::Subtitle { item, .. } => {
                item.size.unwrap_or(0)
            }
            Self::Nzb(entry) => entry.nzb_size,
            Self::Link { target, .. } => target.len() as u64,
            _ => 0,
        }
    }

    /// Unix milliseconds, whole seconds; entries without a date of their own get a fixed one.
    pub fn modified(&self) -> i64 {
        let at = match self {
            Self::Item(item)
            | Self::IdFile(item)
            | Self::Links(Some(item))
            | Self::Link { item, .. }
            | Self::Subtitle { item, .. } => item.created_at,
            Self::Nzb(entry) => entry.created_at,
            _ => 0,
        };
        // Matches WebDAV dates and C#/rclone mounts, so exact-mtime scanners see no change.
        if at > 0 {
            at - at % 1000
        } else {
            FIXED_MODIFIED
        }
    }
}

/// 2000-01-01 UTC. Constant so media servers never see fixed folders as changed.
const FIXED_MODIFIED: i64 = 946_684_800_000;

/// Told which segment (flat index across parts) of which file playback zero-filled.
/// The version is `None` for a read no repair publication coordinates.
pub type FaultReport = Arc<dyn Fn(ItemId, Option<ReadVersion>, usize, Fault) + Send + Sync>;
type GapEntries = Arc<Mutex<HashMap<ItemId, (Option<ReadVersion>, Arc<Gaps>)>>>;

struct Opening {
    /// The item the repair context came from, refreshed when the node had no NZB link.
    item: Item,
    meta: Arc<FileMeta>,
    source: Option<(BlobId, i64)>,
    /// `None` when no repair can publish or be served.
    version: Option<ReadVersion>,
    _lease: Option<ReadLease>,
}

pub struct Vfs {
    db: Db,
    client: Arc<Client>,
    budget: Budget,
    cache: Option<Arc<Cache>>,
    report: Option<FaultReport>,
    fences: fence::Fences,
    /// Whether a repair worker may publish while files are open; set before serving.
    publisher: bool,
    /// Bytes each reader keeps in flight ahead of its position.
    read_ahead: AtomicU64,
    /// Damage caps for gap-tolerant media; off, every file stops at its 3rd fill in a row.
    gap_tolerance: AtomicBool,
    /// Holes of recently read files, shared by all their readers.
    gaps: GapEntries,
    /// Where the tree is mounted for the apps that follow links; link targets start here.
    mount_dir: String,
    sessions: Arc<Sessions>,
    /// Decoded metadata by blob and [`Db::blob_epoch`], so reopening a file skips
    /// fetching and decoding it.
    metas: Metas,
    deleted: Arc<hide::Deleted>,
    /// List and serve the SRT files stored with videos.
    subtitles: bool,
    /// Whether files are served with their stored track-filter patch.
    track_filter: bool,
}

// ponytail: a fixed 64 MB, about 570k segments; make it a setting if libraries outgrow it.
const META_CACHE_BYTES: u64 = 64_000_000;
/// Rough decoded size of one segment: its message id and fields.
const SEGMENT_BYTES: u64 = 112;

/// One shard: each shard caps its entries at its share of the capacity, and one large
/// file's metadata is several MB. Opens are too rare to contend on it.
type Metas = quick_cache::sync::Cache<
    (BlobId, u64),
    (i64, Arc<FileMeta>),
    BySegments,
    RandomState,
    quick_cache::sync::DefaultLifecycle<(BlobId, u64), (i64, Arc<FileMeta>)>,
>;

#[derive(Clone)]
struct BySegments;

impl quick_cache::Weighter<(BlobId, u64), (i64, Arc<FileMeta>)> for BySegments {
    fn weight(&self, _: &(BlobId, u64), (_, meta): &(i64, Arc<FileMeta>)) -> u64 {
        let segments: usize = meta.segment_lists().iter().map(|s| s.items.len()).sum();
        (segments as u64 + 1) * SEGMENT_BYTES
    }
}

impl Vfs {
    /// Readers fetch up to `read_ahead` bytes ahead and share `budget`.
    pub fn new(
        db: Db,
        client: Arc<Client>,
        budget: Budget,
        read_ahead: u64,
        mount_dir: &str,
    ) -> Self {
        Self {
            db,
            client,
            budget,
            cache: None,
            report: None,
            fences: fence::Fences::default(),
            publisher: false,
            read_ahead: AtomicU64::new(read_ahead),
            gap_tolerance: AtomicBool::new(true),
            gaps: Arc::default(),
            mount_dir: mount_dir.trim_end_matches('/').to_owned(),
            sessions: Arc::default(),
            metas: Metas::with_options(
                quick_cache::OptionsBuilder::new()
                    .shards(1)
                    .estimated_items_capacity(1024)
                    .weight_capacity(META_CACHE_BYTES)
                    .build()
                    .expect("both required options are set"),
                BySegments,
                RandomState::new(),
                quick_cache::sync::DefaultLifecycle::default(),
            ),
            deleted: Arc::default(),
            subtitles: false,
            track_filter: false,
        }
    }

    /// Lists and serves the SRT file stored with a video beside it: `<stem>.en.srt` in
    /// `/content` and `/completed-symlinks`, `<id>.en.srt` in `/.ids`. Off, the tree holds
    /// no SRT and looks none up.
    #[must_use]
    pub const fn with_subtitles(mut self) -> Self {
        self.subtitles = true;
        self
    }

    /// Lets [`Self::begin_publication`] replace bytes under open readers.
    #[must_use]
    pub const fn with_repair_publisher(mut self) -> Self {
        self.publisher = true;
        self
    }

    /// Serves each file's stored track-filter patch: every read of a file with a stored
    /// patch returns the patched bytes. The app sets it from the `track-filter`
    /// experiment.
    #[must_use]
    pub const fn with_track_filter(mut self) -> Self {
        self.track_filter = true;
        self
    }

    /// Whether reads coordinate with repairs: a publisher exists or stored repairs may
    /// be served. Without either, files open the plain reader.
    pub fn coordinates_repairs(&self) -> bool {
        self.publisher || self.db.may_have_repairs()
    }

    /// Shared read admission for every FUSE path and handle of an item.
    pub fn read_fence(&self, item: ItemId) -> ReadFence {
        self.fences.get(item)
    }

    /// [`Self::read_fence`] when reads coordinate with repairs.
    pub fn coordinated_fence(&self, item: ItemId) -> Option<ReadFence> {
        self.coordinates_repairs().then(|| self.fences.get(item))
    }

    pub fn uses_database(&self, db: &Db) -> bool {
        self.db.same_owner(db)
    }

    /// Close admission only for this NZB and globally shared named articles.
    pub fn begin_publication(
        &self,
        nzb: BlobId,
        patches: &[infinidysk_core::repair::Patch],
    ) -> std::io::Result<Publication> {
        if !self.publisher {
            return Err(std::io::Error::other(
                "repair publication needs a VFS built with a repair publisher",
            ));
        }
        self.fences.publish(nzb, patches)
    }

    /// Readers serve and keep segments through `cache`.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<Cache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Tells `report` about every segment playback could not get.
    #[must_use]
    pub fn with_report(mut self, report: FaultReport) -> Self {
        self.report = Some(report);
        self
    }

    /// Read-ahead for files opened from now on.
    pub fn set_read_ahead(&self, bytes: u64) {
        self.read_ahead.store(bytes, Ordering::Relaxed);
    }

    /// Whether gap-tolerant media may play past damage up to the health caps.
    pub fn set_gap_tolerance(&self, on: bool) {
        self.gap_tolerance.store(on, Ordering::Relaxed);
    }

    /// Decoded bytes all readers may hold together.
    pub const fn budget(&self) -> &Budget {
        &self.budget
    }

    pub const fn db(&self) -> &Db {
        &self.db
    }

    /// Native aliases and active readers retain their source/article identities.
    pub fn repair_pins(
        &self,
    ) -> (
        std::collections::BTreeSet<BlobId>,
        std::collections::BTreeSet<String>,
    ) {
        let gaps = self
            .gaps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.fences.repair_pins(|item| gaps.contains_key(&item))
    }

    /// Item files open now, and traced reads.
    pub const fn sessions(&self) -> &Arc<Sessions> {
        &self.sessions
    }

    /// The node at `path` (`/`-separated, decoded; leading and repeated `/` ignored).
    pub async fn lookup(&self, path: &str) -> Result<Option<Node>, Error> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.iter().any(|p| *p == "." || *p == "..") {
            return Ok(None);
        }
        let Some((top, rest)) = parts.split_first() else {
            return Ok(Some(Node::Root));
        };
        match *top {
            "README" if rest.is_empty() => Ok(Some(Node::Readme)),
            "content" => {
                let found = self
                    .db
                    .item_by_path(&content_path(rest))
                    .await?
                    .filter(visible)
                    .map(Node::Item);
                if found.is_some() || !self.subtitles {
                    return Ok(found);
                }
                Ok(self
                    .srt_at(rest)
                    .await?
                    .map(|(item, blob)| Node::Subtitle { item, blob }))
            }
            ".ids" => self.lookup_id(rest).await,
            "nzbs" => self.lookup_nzb(rest).await,
            "completed-symlinks" => self.lookup_link(rest).await,
            _ => Ok(None),
        }
    }

    async fn lookup_id(&self, rest: &[&str]) -> Result<Option<Node>, Error> {
        let (shards, file) = rest.split_at(rest.len().min(SHARD_DEPTH));
        let mut prefix = String::with_capacity(SHARD_DEPTH);
        for shard in shards {
            match shard.as_bytes() {
                [c] if HEX.contains(c) => prefix.push(char::from(*c)),
                _ => return Ok(None),
            }
        }
        let [name] = file else {
            return Ok(file.is_empty().then_some(Node::Shard(prefix)));
        };
        let Ok(id) = name.parse::<ItemId>() else {
            if !self.subtitles {
                return Ok(None);
            }
            return self.srt_by_id(&prefix, name).await;
        };
        if *name != id.to_string() || !name.starts_with(&prefix) {
            return Ok(None);
        }
        Ok(self
            .db
            .item(id)
            .await?
            .filter(|i| i.kind != ItemKind::Directory && visible(i))
            .map(Node::IdFile))
    }

    async fn lookup_nzb(&self, rest: &[&str]) -> Result<Option<Node>, Error> {
        let (category, file) = match rest {
            [] => return Ok(Some(Node::Nzbs)),
            [category] => (*category, None),
            [category, file] => (*category, Some(*file)),
            _ => return Ok(None),
        };
        let queue = self.db.queue().await?;
        let mut entries = queue.into_iter().filter(|e| e.category == category);
        Ok(match file {
            None => entries
                .next()
                .map(|_| Node::NzbCategory(category.to_owned())),
            Some(file) => entries.find(|e| e.file_name == file).map(Node::Nzb),
        })
    }

    async fn lookup_link(&self, rest: &[&str]) -> Result<Option<Node>, Error> {
        if rest.is_empty() {
            return Ok(Some(Node::Links(None)));
        }
        let now = Instant::now();
        if (2..=rest.len()).any(|n| self.deleted.hides(&content_path(&rest[..n]), now)) {
            return Ok(None);
        }
        let Some(item) = self
            .db
            .item_by_path(&content_path(rest))
            .await?
            .filter(visible)
        else {
            if !self.subtitles || rest.len() < 3 {
                return Ok(None);
            }
            return self.srt_link_at(rest).await;
        };
        let job = match rest.len() {
            1 => None,
            2 => Some(item.id),
            _ => self
                .db
                .item_by_path(&content_path(&rest[..2]))
                .await?
                .map(|i| i.id),
        };
        if let Some(job) = job
            && !self.db.is_completed_dir(job).await?
        {
            return Ok(None);
        }
        Ok(match (rest.len(), item.kind) {
            (_, ItemKind::Directory) => Some(Node::Links(Some(item))),
            (1 | 2, _) => None,
            _ => Some(self.link(item)),
        })
    }

    /// Accepts an app deleting a download's links or folders under
    /// `/completed-symlinks/<category>/` after it imported them: hides `node` until the
    /// download's history row goes. `false` for anything else, which stays read-only.
    pub async fn delete_link(&self, node: &Node) -> bool {
        let (Node::Links(Some(item)) | Node::Link { item, .. }) = node else {
            return false;
        };
        if item.parent == Some(ItemId::CONTENT) {
            return false;
        }
        // Without the job the entry still hides, while it is asked for.
        let job = match self.db.job_at(hide::job_dir(&item.path)).await {
            Ok(job) => job.map(|(id, _)| id),
            Err(e) => {
                tracing::warn!(
                    reason = %e,
                    "could not look up the download of a deleted completed link; \
                     it shows again once apps stop asking for it"
                );
                None
            }
        };
        hide::hide(&self.deleted, &self.db, &item.path, job);
        true
    }

    fn link(&self, item: Item) -> Node {
        let target = self.id_link(item.id);
        Node::Link { item, target }
    }

    /// The link to the SRT item `srt`: its video's `/.ids` entry with [`SRT_SUFFIX`].
    fn srt_link(&self, srt: Item) -> Node {
        let target = format!("{}{SRT_SUFFIX}", self.id_link(srt.id));
        Node::Link { item: srt, target }
    }

    /// The SRT at `/content/<rest…>`, as its renamed video item and blob, when the folder
    /// lists it.
    async fn srt_at(&self, rest: &[&str]) -> Result<Option<(Item, BlobId)>, Error> {
        let Some((name, dir)) = rest.split_last() else {
            return Ok(None);
        };
        if !name.ends_with(SRT_SUFFIX) {
            return Ok(None);
        }
        let Some(parent) = self
            .db
            .item_by_path(&content_path(dir))
            .await?
            .filter(|p| p.kind == ItemKind::Directory)
        else {
            return Ok(None);
        };
        // The listing's own rule, so a lookup finds exactly what the folder lists.
        let (children, srts) =
            tokio::try_join!(self.db.children(parent.id), self.db.subtitles(parent.id))?;
        Ok(with_srts(children, &srts)
            .into_iter()
            .filter_map(|(_, srt)| srt)
            .find(|(srt, _)| srt.name == *name))
    }

    /// `/completed-symlinks/<rest…>` as the link to an SRT, while its download is completed.
    async fn srt_link_at(&self, rest: &[&str]) -> Result<Option<Node>, Error> {
        let Some((srt, _)) = self.srt_at(rest).await? else {
            return Ok(None);
        };
        let Some(job) = self.db.item_by_path(&content_path(&rest[..2])).await? else {
            return Ok(None);
        };
        if !self.db.is_completed_dir(job.id).await? {
            return Ok(None);
        }
        Ok(Some(self.srt_link(srt)))
    }

    /// `/.ids/<prefix…>/<name>` as `<id>.en.srt`: the SRT stored with visible file `<id>`.
    async fn srt_by_id(&self, prefix: &str, name: &str) -> Result<Option<Node>, Error> {
        let Some(id) = name.strip_suffix(SRT_SUFFIX) else {
            return Ok(None);
        };
        let Ok(item) = id.parse::<ItemId>() else {
            return Ok(None);
        };
        if id != item.to_string() || !id.starts_with(prefix) {
            return Ok(None);
        }
        let Some(video) = self
            .db
            .item(item)
            .await?
            .filter(|i| i.kind != ItemKind::Directory && visible(i))
        else {
            return Ok(None);
        };
        let Some(subtitle) = self.db.subtitle(item).await? else {
            return Ok(None);
        };
        Ok(
            srt_item(&video, subtitle, name.to_owned()).map(|item| Node::Subtitle {
                item,
                blob: subtitle.blob,
            }),
        )
    }

    /// Where a file's `/.ids` entry is under the mount directory; links point here.
    pub fn id_link(&self, id: ItemId) -> String {
        format!("{}/{}", self.mount_dir, id.ids_path())
    }

    /// Children of a directory, in listing order; empty for files.
    pub async fn list(&self, node: &Node) -> Result<Vec<Node>, Error> {
        Ok(match node {
            Node::Root => {
                let content = self
                    .db
                    .item(ItemId::CONTENT)
                    .await?
                    .ok_or(Error::Corrupt("/content is missing"))?;
                vec![
                    Node::Shard(String::new()),
                    Node::Readme,
                    Node::Links(None),
                    Node::Item(content),
                    Node::Nzbs,
                ]
            }
            Node::Item(item) if item.kind == ItemKind::Directory && self.subtitles => {
                let children = self.db.children(item.id).await?;
                let srts = self.db.subtitles(item.id).await?;
                let mut nodes = Vec::with_capacity(children.len());
                for (child, srt) in with_srts(children, &srts) {
                    nodes.push(Node::Item(child));
                    nodes.extend(srt.map(|(item, blob)| Node::Subtitle { item, blob }));
                }
                nodes
            }
            Node::Item(item) if item.kind == ItemKind::Directory => self
                .db
                .children(item.id)
                .await?
                .into_iter()
                .filter(visible)
                .map(Node::Item)
                .collect(),
            Node::Shard(prefix) if prefix.len() < SHARD_DEPTH => HEX
                .iter()
                .map(|c| Node::Shard(format!("{prefix}{}", char::from(*c))))
                .collect(),
            Node::Shard(prefix) if self.subtitles => {
                let (start, end) = id_range(prefix)?;
                let files = self.db.files_in_id_range(start, end).await?;
                let srts: HashMap<ItemId, Subtitle> = self
                    .db
                    .subtitles_in_id_range(start, end)
                    .await?
                    .into_iter()
                    .collect();
                let mut nodes = Vec::with_capacity(files.len());
                for file in files.into_iter().filter(visible) {
                    let srt = srts.get(&file.id).and_then(|&subtitle| {
                        let name = format!("{}{SRT_SUFFIX}", file.id);
                        srt_item(&file, subtitle, name).map(|item| Node::Subtitle {
                            item,
                            blob: subtitle.blob,
                        })
                    });
                    nodes.push(Node::IdFile(file));
                    nodes.extend(srt);
                }
                nodes
            }
            Node::Shard(prefix) => {
                let (start, end) = id_range(prefix)?;
                self.db
                    .files_in_id_range(start, end)
                    .await?
                    .into_iter()
                    .filter(visible)
                    .map(Node::IdFile)
                    .collect()
            }
            Node::Nzbs => {
                let mut categories: Vec<String> = self
                    .db
                    .queue()
                    .await?
                    .into_iter()
                    .map(|e| e.category)
                    .filter(|c| !c.is_empty() && !c.contains('/'))
                    .collect();
                categories.sort_unstable();
                categories.dedup();
                categories.into_iter().map(Node::NzbCategory).collect()
            }
            Node::NzbCategory(category) => {
                let mut entries: Vec<QueueEntry> = self
                    .db
                    .queue()
                    .await?
                    .into_iter()
                    .filter(|e| &e.category == category && !e.file_name.contains('/'))
                    .collect();
                entries.sort_by(|a, b| a.file_name.cmp(&b.file_name));
                entries.into_iter().map(Node::Nzb).collect()
            }
            Node::Links(None) => self
                .db
                .children(ItemId::CONTENT)
                .await?
                .into_iter()
                .filter(|i| i.kind == ItemKind::Directory)
                .map(|i| Node::Links(Some(i)))
                .collect(),
            Node::Links(Some(dir)) if dir.parent == Some(ItemId::CONTENT) => self
                .db
                .completed_dirs(dir.id)
                .await?
                .into_iter()
                .filter(|i| !self.deleted.hides(&i.path, Instant::now()))
                .map(|i| Node::Links(Some(i)))
                .collect(),
            Node::Links(Some(dir)) if self.subtitles => {
                let children = self.db.children(dir.id).await?;
                let srts = self.db.subtitles(dir.id).await?;
                let mut nodes = Vec::with_capacity(children.len());
                for (child, srt) in with_srts(children, &srts) {
                    if !self.deleted.hides(&child.path, Instant::now()) {
                        nodes.push(match child.kind {
                            ItemKind::Directory => Node::Links(Some(child)),
                            _ => self.link(child),
                        });
                    }
                    if let Some((srt, _)) = srt
                        && !self.deleted.hides(&srt.path, Instant::now())
                    {
                        nodes.push(self.srt_link(srt));
                    }
                }
                nodes
            }
            Node::Links(Some(dir)) => self
                .db
                .children(dir.id)
                .await?
                .into_iter()
                .filter(|i| visible(i) && !self.deleted.hides(&i.path, Instant::now()))
                .map(|i| match i.kind {
                    ItemKind::Directory => Node::Links(Some(i)),
                    _ => self.link(i),
                })
                .collect(),
            _ => Vec::new(),
        })
    }

    /// A reader over a file's bytes; `None` for directories. Item files are listed in
    /// [`sessions`](Self::sessions) while open.
    pub async fn open(&self, node: &Node, origin: Origin) -> Result<Option<Handle>, Error> {
        let memory =
            |bytes: Vec<u8>| Ok(Some(Handle::new(Reader::Memory(Cursor::new(bytes)), None)));
        match node {
            Node::Readme => memory(README.as_bytes().to_vec()),
            Node::Link { target, .. } => memory(target.clone().into_bytes()),
            Node::Nzb(entry) => {
                let raw = self
                    .db
                    .blob(entry.nzb_blob)
                    .await?
                    .ok_or(Error::Corrupt("NZB blob is missing"))?;
                memory(blob::decode_nzb(&raw)?)
            }
            Node::Subtitle { blob: id, .. } => {
                let raw = self
                    .db
                    .blob(*id)
                    .await?
                    .ok_or(Error::Corrupt("subtitle blob is missing"))?;
                memory(blob::decode_subtitle(&raw)?)
            }
            Node::Item(item) | Node::IdFile(item) if item.kind != ItemKind::Directory => {
                let Opening {
                    item: current,
                    meta,
                    source,
                    version,
                    _lease,
                } = self.opening(item).await?;
                let session =
                    self.sessions
                        .start(item.id, item.path.clone(), item.size.unwrap_or(0), origin);
                let side = self
                    .stored_patch(item.id)
                    .await?
                    .map(|patch| (patch, self.analysis(current.clone()), version.clone()));
                let reader = live::Opened {
                    db: self.db.clone(),
                    item: current,
                    client: Arc::clone(&self.client),
                    budget: self.budget.clone(),
                    cache: self.cache.clone(),
                    read_ahead: self.read_ahead.load(Ordering::Relaxed),
                    trace: session.trace(),
                    report: self.report.clone(),
                    gaps: Some((
                        Arc::clone(&self.gaps),
                        self.gap_tolerance.load(Ordering::Relaxed),
                    )),
                    watch: Some(session.watch()),
                }
                .reader(&meta, source, version)?;
                let reader = match side {
                    Some((patch, side, version)) => {
                        patched(reader, patch, side, &meta, source, version)
                    }
                    None => reader,
                };
                Ok(Some(Handle::new(reader, Some(session))))
            }
            _ => Ok(None),
        }
    }

    /// A reader for media analysis: shared cache, minimum read window, no session or
    /// fault reports, and reads fail instead of zero-filling.
    pub async fn open_analysis(&self, item: &Item) -> Result<Reader, Error> {
        let Opening {
            item,
            meta,
            source,
            version,
            _lease,
        } = self.opening(item).await?;
        let patch = self.stored_patch(item.id).await?;
        let opened = self.analysis(item);
        let Some(patch) = patch else {
            return analysis_reader(opened, &meta, source, version);
        };
        let reader = analysis_reader(opened.clone(), &meta, source, version.clone())?;
        Ok(patched(reader, patch, opened, &meta, source, version))
    }

    /// The options of an analysis reader: shared cache, minimum read window, no session,
    /// fault reports, gaps or watch, so reads fail instead of zero-filling.
    fn analysis(&self, item: Item) -> live::Opened {
        live::Opened {
            db: self.db.clone(),
            item,
            client: Arc::clone(&self.client),
            budget: self.budget.clone(),
            cache: self.cache.clone(),
            read_ahead: 0,
            trace: None,
            report: None,
            gaps: None,
            watch: None,
        }
    }

    /// The item's stored track-filter patch to serve: `None` with the switch off, when
    /// none is stored, or when the stored one is unreadable.
    async fn stored_patch(&self, item: ItemId) -> Result<Option<Patch>, Error> {
        if !self.track_filter {
            return Ok(None);
        }
        // ponytail: one query and one decode per open, a few MB at most for a large Cues;
        // cache decoded patches beside `metas` if range requests make opens frequent.
        let Some(raw) = self.db.track_filter(item).await? else {
            return Ok(None);
        };
        match blob::decode_track_filter(&raw) {
            Ok(Outcome::Patch(patch)) => Ok(Some(patch)),
            Ok(Outcome::NoPatch { .. }) => Ok(None),
            Err(error) => {
                tracing::warn!(
                    item = %item,
                    reason = %error,
                    "the stored track-filter patch is unreadable; serving the file unchanged"
                );
                Ok(None)
            }
        }
    }

    async fn opening(&self, item: &Item) -> Result<Opening, Error> {
        if !self.coordinates_repairs() {
            let (_, meta) = self.meta(item).await?;
            return Ok(Opening {
                item: item.clone(),
                meta,
                source: None,
                version: None,
                _lease: None,
            });
        }
        // A retained node may predate a restored NZB link; without it the repair
        // context below could not find committed repairs.
        let current;
        let item = if item.nzb_blob.is_none() {
            current = self.db.item(item.id).await?;
            current.as_ref().unwrap_or(item)
        } else {
            item
        };
        // A health write can advance the metadata generation mid-open; reload a few times.
        let mut stale = 0;
        loop {
            let stamp = self.fences.stamp();
            let (generation, meta) = self.meta(item).await?;
            match self
                .fences
                .admit(stamp, item.id, scope::Scope::new(item.nzb_blob, &meta))
            {
                fence::Admission::Retry => {}
                fence::Admission::Wait(mut done) => {
                    let _ = done.changed().await;
                }
                fence::Admission::Ready(fence) => {
                    let lease = fence.read().await?;
                    if stamp != self.fences.stamp() {
                        continue;
                    }
                    let Some(source) = self.repair_context(item, generation, &meta).await? else {
                        stale += 1;
                        if stale >= 3 {
                            return Err(Error::Corrupt(
                                "repair metadata changed while opening file",
                            ));
                        }
                        continue;
                    };
                    return Ok(Opening {
                        item: item.clone(),
                        meta,
                        source,
                        version: Some(fence.version()),
                        _lease: Some(lease),
                    });
                }
            }
        }
    }

    async fn repair_context(
        &self,
        item: &Item,
        meta_generation: i64,
        meta: &FileMeta,
    ) -> Result<Option<Option<(BlobId, i64)>>, Error> {
        let Some((metadata, nzb)) = item.meta_blob.zip(item.nzb_blob) else {
            return Ok(Some(None));
        };
        let Some((generation, current)) =
            self.db.repair_generations(item.id, metadata, nzb).await?
        else {
            return if self.db.may_have_repairs() && meta.has_placeholders() {
                Err(Error::Corrupt("repair source changed while opening file"))
            } else {
                Ok(Some(None))
            };
        };
        // Cached metadata can straddle a blob update; never pair it with newer NZB bytes.
        // `None` asks the caller to reload the metadata and admit again.
        if current != meta_generation {
            return Ok(None);
        }
        Ok(Some(Some((nzb, generation))))
    }

    /// The file's decoded metadata and its blob generation; concurrent first opens
    /// fetch it once.
    async fn meta(&self, item: &Item) -> Result<(i64, Arc<FileMeta>), Error> {
        let id = item
            .meta_blob
            .ok_or(Error::Corrupt("file has no metadata"))?;
        // Read before the blob, so an update racing this load lands under a newer epoch.
        let key = (id, self.db.blob_epoch());
        self.metas
            .get_or_insert_async(&key, async {
                let (generation, raw) = self
                    .db
                    .blob_with_generation(id)
                    .await?
                    .ok_or(Error::Corrupt("metadata blob is missing"))?;
                Ok((generation, Arc::new(blob::decode_meta(&raw)?)))
            })
            .await
    }

    /// Like [`open_analysis`](Self::open_analysis), but uncached, for a file not stored yet.
    pub fn open_meta(&self, meta: &FileMeta) -> Result<Reader, Error> {
        Ok(Reader::new(meta, None, &self.client, &self.budget, None, 0, None, None)?.into_strict())
    }
}

/// An analysis reader from `opened`: one that follows repair publications waits for an
/// active one to end, since it holds no read lease.
/// `reader` with `patch` applied; `side` opens the strict reader that checks provider
/// bytes.
fn patched(
    reader: Reader,
    patch: Patch,
    side: live::Opened,
    meta: &Arc<FileMeta>,
    source: Option<(BlobId, i64)>,
    version: Option<ReadVersion>,
) -> Reader {
    let build: patch::Build = {
        let meta = Arc::clone(meta);
        Arc::new(move || analysis_reader(side.clone(), &meta, source, version.clone()))
    };
    Reader::Patched(Box::new(patch::Patched::new(
        reader,
        Arc::new(patch),
        meta,
        build,
    )))
}

fn analysis_reader(
    opened: live::Opened,
    meta: &Arc<FileMeta>,
    source: Option<(BlobId, i64)>,
    version: Option<ReadVersion>,
) -> Result<Reader, Error> {
    let mut reader = opened.reader(meta, source, version)?;
    if let Reader::Live(live) = &mut reader {
        live.settle_publications();
    }
    Ok(reader)
}

/// Hidden files wait for their replacement and are not served.
fn visible(item: &Item) -> bool {
    item.health_state != HealthState::Hidden
}

/// The SRT stored with `video` as an item of its own: the video's item named `name`, at
/// the SRT's `/content` path, the SRT's size and no blobs. `None` when the video's name
/// gives no SRT name.
fn srt_item(video: &Item, subtitle: Subtitle, name: String) -> Option<Item> {
    let srt = srt_name(&video.name)?;
    let (dir, _) = video.path.rsplit_once('/')?;
    Some(Item {
        name,
        path: format!("{dir}/{srt}"),
        size: Some(subtitle.size),
        meta_blob: None,
        nzb_blob: None,
        ..video.clone()
    })
}

/// The visible `children`, in order, each with the SRT item and blob listed right after
/// it. An SRT is left out when a child or an earlier SRT has its name, compared folded.
fn with_srts(
    children: Vec<Item>,
    srts: &[(ItemId, Subtitle)],
) -> Vec<(Item, Option<(Item, BlobId)>)> {
    if srts.is_empty() {
        return children
            .into_iter()
            .filter(visible)
            .map(|child| (child, None))
            .collect();
    }
    let mut taken: std::collections::HashSet<String> =
        children.iter().map(|c| fold(&c.name)).collect();
    let srts: HashMap<ItemId, Subtitle> = srts.iter().copied().collect();
    children
        .into_iter()
        .filter(visible)
        .map(|child| {
            let srt = srts
                .get(&child.id)
                .filter(|_| child.kind != ItemKind::Directory)
                .and_then(|&subtitle| {
                    let name = srt_name(&child.name)?;
                    taken
                        .insert(fold(&name))
                        .then(|| srt_item(&child, subtitle, name))
                        .flatten()
                        .map(|item| (item, subtitle.blob))
                });
            (child, srt)
        })
        .collect()
}

/// `/content/<rest…>` for path components `rest`.
fn content_path(rest: &[&str]) -> String {
    let mut path = "/content".to_owned();
    for part in rest {
        path.push('/');
        path.push_str(part);
    }
    path
}

/// Ids starting with the hex `prefix`, as `start..end` (`None` = unbounded).
fn id_range(prefix: &str) -> Result<(ItemId, Option<ItemId>), Error> {
    let bits = 4 * u32::try_from(prefix.len()).map_err(|_| Error::Corrupt("shard prefix"))?;
    let value = u128::from_str_radix(prefix, 16).map_err(|_| Error::Corrupt("shard prefix"))?;
    let shift = 128 - bits;
    let end = value
        .checked_add(1)
        .filter(|end| end.leading_zeros() >= 128 - bits)
        .map(|end| ItemId(Uuid::from_u128(end << shift)));
    Ok((ItemId(Uuid::from_u128(value << shift)), end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_ranges_cover_exactly_the_prefix() {
        let (start, end) = id_range("abcde").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(start.0, Uuid::from_u128(0xabcde << 108));
        assert_eq!(end.map(|e| e.0), Some(Uuid::from_u128(0xabcdf << 108)));
        assert_eq!(id_range("fffff").map(|r| r.1).ok(), Some(None));
    }
}
