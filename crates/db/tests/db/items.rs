use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{
    Db, HealthState, HealthStatus, HistoryEntry, Item, JobStatus, ListingChange, QueueEntry,
    Recheck,
};

/// Listing changes go out after their commit, and only for writes that changed
/// something.
pub(super) async fn listing_changes_follow_committed_writes(db: &Db) {
    use tokio::sync::broadcast::error::TryRecvError;

    let mut listings = db.subscribe_listings();
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let job = QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "listing.nzb".into(),
        job_name: "listing job".into(),
        category: "tv".into(),
        priority: 0,
        post_processing: 3,
        nzb_blob: BlobId::new(),
        nzb_size: 3,
        total_bytes: 1,
        paused: false,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue(&job, b"nzb").await.expect("enqueue");
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Nzbs)));
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    let mut dir = Item::child(&content, "listing job", ItemKind::Directory).expect("valid");
    dir.nzb_blob = Some(job.nzb_blob);
    let mut file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("valid");
    let meta = BlobId::new();
    file.meta_blob = Some(meta);
    file.nzb_blob = Some(job.nzb_blob);
    file.size = Some(1);
    let history = HistoryEntry {
        id: job.id,
        created_at: 2,
        file_name: job.file_name.clone(),
        job_name: job.job_name.clone(),
        category: job.category.clone(),
        status: JobStatus::Completed,
        total_bytes: job.total_bytes,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    };
    assert!(
        db.finish_job(
            &history,
            &[dir.clone(), file.clone()],
            &[(meta, b"meta")],
            &[],
            &[],
            &[]
        )
        .await
        .expect("finish")
    );
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Nzbs)));
    let Ok(ListingChange::Items(items)) = listings.try_recv() else {
        panic!("finishing names the published items");
    };
    assert!(items.contains(&(file.path.clone(), Some(file.id))));
    assert!(items.contains(&(dir.path.clone(), None)));
    assert_eq!(
        db.item_by_path(&file.path).await.expect("query"),
        Some(file.clone()),
        "announced only once queryable"
    );
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
    assert!(
        db.announced_refreshes()
            .await
            .expect("query")
            .iter()
            .any(|(category, _)| category == "tv"),
        "its Arr refresh is readable once its listings went out"
    );

    assert!(
        !db.finish_job(&history, &[], &[], &[], &[], &[])
            .await
            .expect("finish")
    );
    assert!(!db.remove_job(job.id).await.expect("remove"));
    assert!(
        matches!(listings.try_recv(), Err(TryRecvError::Empty)),
        "no-ops change no listing"
    );

    assert_eq!(db.delete_history(&[job.id]).await.expect("delete"), 1);
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Completed)));
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
    assert!(
        db.item_by_path(&file.path).await.expect("query").is_some(),
        "deleting history keeps the content"
    );
    assert_eq!(db.delete_history(&[job.id]).await.expect("delete"), 0);
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    // Visibility follows the stored state, whatever state the writer read before.
    let health = |state| HealthStatus {
        state,
        ..HealthStatus::default()
    };
    let shown = Some((file.path.clone(), Some(file.id)));
    for (state, announced) in [
        (HealthState::Suspect, false),
        (HealthState::Hidden, true),
        (HealthState::Hidden, false),
        (HealthState::Suspect, true),
    ] {
        db.set_health(file.id, &health(state), Recheck::None)
            .await
            .expect("set health");
        let sent = match listings.try_recv() {
            Ok(ListingChange::Items(items)) => items.first().cloned(),
            Err(TryRecvError::Empty) => None,
            other => panic!("{state:?}: unexpected {other:?}"),
        };
        assert_eq!(
            sent,
            if announced { shown.clone() } else { None },
            "{state:?}"
        );
    }
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    db.delete_item(dir.id).await.expect("delete");
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Tree)));
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    // Files brought back from another install show like any other.
    let imported = Item::child(&content, "imported job", ItemKind::Directory).expect("valid");
    db.import_items(&[(imported.clone(), HealthStatus::default())], &[])
        .await
        .expect("import");
    let Ok(ListingChange::Items(items)) = listings.try_recv() else {
        panic!("imported items are announced");
    };
    assert_eq!(items.as_ref(), [(imported.path.clone(), None)]);
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    let imported = HistoryEntry {
        id: JobId::new(),
        download_dir: Some(imported.id),
        nzb_blob: None,
        ..history
    };
    db.import_history(&[imported])
        .await
        .expect("import history");
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Completed)));
    db.import_history(&[]).await.expect("import nothing");
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
}

/// A file's track-filter blob is written with its job, survives a reconnect, goes when the
/// file goes and stays while only its siblings and old NZBs go.
pub(super) async fn track_filter_blobs_live_and_die_with_their_item(db: &Db, url: &str) {
    db.set_nzb_retention_days(0);
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let job = QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "filter.nzb".into(),
        job_name: "filter job".into(),
        category: "tv".into(),
        priority: 0,
        post_processing: 3,
        nzb_blob: BlobId::new(),
        nzb_size: 3,
        total_bytes: 1,
        paused: false,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue(&job, b"nzb").await.expect("enqueue");
    let mut dir = Item::child(&content, "filter job", ItemKind::Directory).expect("valid");
    dir.nzb_blob = Some(job.nzb_blob);
    let file = |name| {
        let mut file = Item::child(&dir, name, ItemKind::NzbFile).expect("valid");
        file.meta_blob = Some(BlobId::new());
        file.nzb_blob = Some(job.nzb_blob);
        file.size = Some(1);
        file
    };
    let (clip, sidecar) = (file("Clip.mkv"), file("Clip.nfo"));
    let filter = BlobId::new();
    let history = HistoryEntry {
        id: job.id,
        created_at: 2,
        file_name: job.file_name.clone(),
        job_name: job.job_name.clone(),
        category: job.category.clone(),
        status: JobStatus::Completed,
        total_bytes: job.total_bytes,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    };
    let metas = [clip.meta_blob, sidecar.meta_blob].map(|m| m.expect("set"));
    assert!(
        db.finish_job(
            &history,
            &[dir.clone(), clip.clone(), sidecar.clone()],
            &[
                (metas[0], b"meta"),
                (metas[1], b"meta"),
                (filter, b"filter")
            ],
            &[],
            &[(clip.id, filter)],
            &[]
        )
        .await
        .expect("finish")
    );
    assert_eq!(
        db.track_filter(clip.id).await.expect("query").as_deref(),
        Some(&b"filter"[..])
    );
    assert_eq!(db.track_filter(sidecar.id).await.expect("query"), None);
    assert_eq!(
        db.item(clip.id).await.expect("query"),
        Some(clip.clone()),
        "the item reads as it was written"
    );

    let reopened = Db::connect(url).await.expect("reconnect");
    assert_eq!(
        reopened
            .track_filter(clip.id)
            .await
            .expect("query")
            .as_deref(),
        Some(&b"filter"[..]),
        "kept across a reconnect"
    );
    reopened.close().await;

    // Offered to the NZB cleanup as long unreferenced, it stays while its item links it.
    let offer = "UPDATE blobs SET unreferenced_at = 1 WHERE id = $1";
    if url.starts_with("sqlite:") {
        let raw = sqlx::SqlitePool::connect(url).await.expect("open");
        sqlx::query(offer)
            .bind(filter.0)
            .execute(&raw)
            .await
            .expect("offer");
        raw.close().await;
    } else {
        let raw = sqlx::PgPool::connect(url).await.expect("open");
        sqlx::query(offer)
            .bind(filter.0)
            .execute(&raw)
            .await
            .expect("offer");
        raw.close().await;
    }
    db.set_nzb_retention_days(1);
    db.delete_expired_nzbs().await.expect("expire");
    assert_eq!(
        db.track_filter(clip.id).await.expect("query").as_deref(),
        Some(&b"filter"[..]),
        "the cleanup counts the item's link"
    );
    db.set_nzb_retention_days(0);

    db.delete_item(sidecar.id).await.expect("delete");
    assert_eq!(db.delete_history(&[job.id]).await.expect("delete"), 1);
    db.delete_expired_nzbs().await.expect("expire");
    assert_eq!(
        db.track_filter(clip.id).await.expect("query").as_deref(),
        Some(&b"filter"[..]),
        "a sibling's deletion and the NZB cleanup leave it"
    );
    assert!(db.blob_ids().await.expect("query").contains(&filter));

    // With a retention the NZB stays a while, but the outcome goes at once with its file.
    db.set_nzb_retention_days(1);
    db.delete_item(clip.id).await.expect("delete");
    let blobs = db.blob_ids().await.expect("query");
    assert!(!blobs.contains(&filter), "it goes with its file");
    assert!(!blobs.contains(&metas[0]));
    assert!(
        blobs.contains(&job.nzb_blob),
        "the NZB is kept for its retention"
    );
    assert_eq!(db.item(dir.id).await.expect("query"), None);
}

/// An SRT made after the import is stored once, on a file that has its metadata, and its
/// file's listing is announced; a store that stores nothing announces nothing and leaves
/// no blob.
pub(super) async fn subtitles_stored_after_the_import(db: &Db) {
    use tokio::sync::broadcast::error::TryRecvError;

    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let dir = Item::child(&content, "made-later", ItemKind::Directory).expect("valid");
    let mut file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("valid");
    let meta = BlobId::new();
    file.meta_blob = Some(meta);
    db.insert(&[dir.clone(), file.clone()], &[(meta, b"meta")])
        .await
        .expect("insert");
    let mut listings = db.subscribe_listings();
    let blobs = db.blob_ids().await.expect("query").len();

    assert!(db.store_subtitle(file.id, b"made", 7).await.expect("store"));
    let Ok(ListingChange::Items(items)) = listings.try_recv() else {
        panic!("a stored SRT announces its file");
    };
    assert_eq!(&items[..], [(file.path.clone(), Some(file.id))]);
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
    let made = db.subtitle(file.id).await.expect("query").expect("stored");
    assert_eq!(made.size, 7);
    assert_eq!(
        db.blob(made.blob).await.expect("query").as_deref(),
        Some(&b"made"[..])
    );

    // A second store, a missing id and a folder store nothing.
    assert!(
        !db.store_subtitle(file.id, b"again", 9)
            .await
            .expect("store")
    );
    assert!(
        !db.store_subtitle(ItemId::new(), b"none", 4)
            .await
            .expect("store")
    );
    assert!(!db.store_subtitle(dir.id, b"dir", 3).await.expect("store"));
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(db.subtitle(file.id).await.expect("query"), Some(made));
    assert_eq!(db.subtitle(dir.id).await.expect("query"), None);
    assert_eq!(
        db.blob_ids().await.expect("query").len(),
        blobs + 1,
        "only the stored SRT added a blob"
    );

    db.delete_item(dir.id).await.expect("delete");
    assert_eq!(db.blob(made.blob).await.expect("query"), None);
}
