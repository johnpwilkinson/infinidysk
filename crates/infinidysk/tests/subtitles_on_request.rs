//! The served app with "English subtitles as a separate file" and "English subtitles made
//! on request" on: imports read no subtitle block, and an MKV's SRT is made, stored and
//! listed when asked for through `/api/v1/files/{id}/subtitle`.
//!
//! Its own test binary: experiments are set once per process.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk::app::{Boot, serve};
use infinidysk_core::ItemId;
use infinidysk_db::{Db, JobStatus};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::{Queue, Submission};
use infinidysk_testkit::{Article, GeneratedMkv, LoopbackServer, MkvSpec, SubtitleSpec, post};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// Small articles, so a block's articles are a small share of the file's.
const ARTICLE: usize = 512;
const PREFIX: &str = "s";
const FOLDER: &str = "/content/tv/job";

/// Sends one raw HTTP/1.1 request; returns the status line and body.
async fn send(addr: SocketAddr, request: &str) -> (String, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_owned(), body.to_owned())
}

fn admin_request(method: &str, path: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-Api-Key: adminkey\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The status line and JSON body of an admin API request.
async fn admin(addr: SocketAddr, method: &str, path: &str) -> (String, Value) {
    let (code, body) = send(addr, &admin_request(method, path, "")).await;
    let body = serde_json::from_str(&body).unwrap_or(Value::Null);
    (code, body)
}

/// Starts a fresh install with the `WebDAV` password `pw`, admin key `adminkey` and SAB
/// key `sabkey`.
async fn launch() -> (
    SocketAddr,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<infinidysk::app::Exit>>,
) {
    let path = std::env::temp_dir().join(format!("infinidysk-srt-{}.sqlite", ItemId::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let boot = Boot {
        listen: addr,
        database_url: format!("sqlite:{}", path.display()),
        database_source: infinidysk::database::Source::Env,
        uid: 0,
        gid: 0,
        trace_minutes: 0,
        metrics_path: path.with_extension("metrics.sqlite"),
        log_dir: path.with_extension("logs"),
        home: path.with_extension("config"),
        config_dir: path.with_extension("config"),
        ffprobe: "ffprobe".to_owned(),
        api_docs: false,
    };
    let vars = vec![
        ("INFINIDYSK__WEBDAV__PASSWORD".to_owned(), "pw".to_owned()),
        (
            "INFINIDYSK__AUTH__API_KEY".to_owned(),
            "adminkey".to_owned(),
        ),
        ("INFINIDYSK__SAB__API_KEY".to_owned(), "sabkey".to_owned()),
    ];
    let cancel = CancellationToken::new();
    let server = tokio::spawn({
        let cancel = cancel.clone();
        async move { serve(listener, &boot, vars, cancel).await }
    });
    (addr, cancel, server)
}

/// The NZB of `articles`, one `len`-byte file in `ARTICLE`-byte articles.
fn nzb(articles: &[Article], len: usize) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\"?><nzb><file poster=\"p\" date=\"0\" subject=\"Clip.mkv\">\
         <groups><group>a.b</group></groups><segments>",
    );
    for (i, a) in articles.iter().enumerate() {
        let payload = ARTICLE.min(len - i * ARTICLE);
        let bytes = payload + payload / 50 + 1;
        write!(
            xml,
            "<segment bytes=\"{bytes}\" number=\"{}\">{}</segment>",
            i + 1,
            a.message_id
        )
        .unwrap();
    }
    xml.push_str("</segments></file></nzb>");
    xml
}

/// Message ids of the articles holding any byte of `ranges`.
fn articles_over(ranges: &[Range<u64>]) -> BTreeSet<String> {
    let article = ARTICLE as u64;
    ranges
        .iter()
        .filter(|r| r.start < r.end)
        .flat_map(|r| r.start / article..=(r.end - 1) / article)
        .map(|index| format!("{PREFIX}-{index}@loopback"))
        .collect()
}

/// What reading the blocks of `track` may touch, as the queue's subtitle tests define it.
fn block_ranges(file: &GeneratedMkv, track: u64) -> Vec<Range<u64>> {
    file.blocks
        .iter()
        .filter(|b| b.track == track)
        .map(|b| b.cluster_at + 5 + b.relative..b.at + b.len)
        .collect()
}

/// The bodies an import without SRTs fetches, by the queue alone on a server of its own.
async fn import_without_srts(articles: Vec<Article>, xml: &str) -> BTreeSet<String> {
    let server = LoopbackServer::start(articles).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 5,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
        key: "p0".to_owned(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]);
    let path = std::env::temp_dir().join(format!("infinidysk-srt-base-{}.sqlite", ItemId::new()));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let queue = Queue::new(db.clone(), Arc::new(client));
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, xml.as_bytes()).await.unwrap();
    assert!(queue.process_next().await);
    let history = db.history_entry(id).await.unwrap().unwrap();
    assert_eq!(history.status, JobStatus::Completed);
    server.served().into_iter().collect()
}

/// Polls until `done` gives a value, for at most 30 s.
async fn wait<T>(what: &str, mut done: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(value) = done().await {
            return value;
        }
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_on_request_mode_imports_without_srts_and_makes_one_when_asked() {
    infinidysk_core::enable_experiments(&[
        "english-subtitles".into(),
        "english-subtitles-on-request".into(),
    ]);
    let file = MkvSpec::text_subtitles(vec![
        SubtitleSpec::new(Some("ger"), Some("de"), false),
        SubtitleSpec::new(Some("eng"), Some("en"), false),
        SubtitleSpec::new(Some("fre"), Some("fr"), false),
    ])
    .generate();
    let articles = post(PREFIX, "Clip.mkv", &file.data, ARTICLE);
    let xml = nzb(&articles, file.data.len());
    // Articles only the English track's blocks need: an import that made SRTs would read
    // them, one that does not leaves them alone.
    let baseline = import_without_srts(articles.clone(), &xml).await;
    let index = articles_over(&file.index_reads());
    let english_only: BTreeSet<String> = articles_over(&block_ranges(&file, 4))
        .into_iter()
        .filter(|id| !index.contains(id) && !baseline.contains(id))
        .collect();
    assert!(!english_only.is_empty());

    let provider = LoopbackServer::start(articles).await.unwrap();
    let (addr, cancel, server) = launch().await;

    // Listed with its title.
    let (code, view) = admin(addr, "GET", "/api/v1/settings").await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let experiments = view["experiments"].as_array().unwrap();
    assert!(
        experiments
            .iter()
            .any(|e| e["name"] == "english-subtitles-on-request"
                && e["title"] == "English subtitles made on request"),
        "{experiments:?}"
    );
    let mut settings = view["settings"].clone();
    settings["providers"] = json!([{
        "hostname": "127.0.0.1", "port": provider.addr().port(), "tls": false,
    }]);
    let put = admin_request("PUT", "/api/v1/settings", &settings.to_string());
    assert_eq!(send(addr, &put).await.0, "HTTP/1.1 200 OK");

    let multipart = format!(
        "--b\r\nContent-Disposition: form-data; name=\"nzbfile\"; filename=\"job.nzb\"\r\n\r\n{xml}\r\n--b--\r\n"
    );
    let add = format!(
        "POST /api?mode=addfile&cat=tv&apikey=sabkey HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
         Content-Type: multipart/form-data; boundary=b\r\nContent-Length: {}\r\n\r\n{multipart}",
        multipart.len()
    );
    assert_eq!(send(addr, &add).await.0, "HTTP/1.1 200 OK");
    let history = "GET /api?mode=history&output=json&apikey=sabkey HTTP/1.1\r\nHost: x\r\n\
                   Connection: close\r\n\r\n";
    wait("the job completes", async || {
        let (_, body) = send(addr, history).await;
        let body: Value = serde_json::from_str(&body).unwrap();
        let status = body["history"]["slots"][0]["status"].as_str()?.to_owned();
        assert_ne!(status, "Failed", "{body}");
        (status == "Completed").then_some(())
    })
    .await;

    // The import read none of the articles only the English track needs.
    let served: BTreeSet<String> = provider.served().into_iter().collect();
    let read: Vec<&String> = english_only.intersection(&served).collect();
    assert!(read.is_empty(), "the import read {read:?}");

    let (code, listing) = admin(addr, "GET", &format!("/api/v1/files?path={FOLDER}")).await;
    assert_eq!(code, "HTTP/1.1 200 OK");
    let entries = listing["entries"].as_array().unwrap();
    let names: Vec<&str> = entries
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["job.mkv"]);
    let id = entries[0]["item_id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/files/{id}/subtitle");

    // Only with the admin key.
    let anonymous = format!("POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    assert_eq!(send(addr, &anonymous).await.0, "HTTP/1.1 401 Unauthorized");

    assert_eq!(
        admin(addr, "GET", &path).await,
        ("HTTP/1.1 200 OK".to_owned(), json!({"state": "not_asked"}))
    );
    assert_eq!(
        admin(addr, "POST", &path).await,
        (
            "HTTP/1.1 202 Accepted".to_owned(),
            json!({"state": "making"})
        )
    );
    let srt = file.srt(4);
    let stored = json!({"state": "stored", "size_bytes": srt.len()});
    let state = wait("the SRT is stored", async || {
        let (_, state) = admin(addr, "GET", &path).await;
        (state["state"] != "making").then_some(state)
    })
    .await;
    assert_eq!(state, stored);

    // Listed beside the MKV in WebDAV; admin:pw.
    let propfind = format!(
        "PROPFIND {FOLDER} HTTP/1.1\r\nHost: x\r\nDepth: 1\r\nConnection: close\r\n\
         Authorization: Basic YWRtaW46cHc=\r\n\r\n"
    );
    let (code, body) = send(addr, &propfind).await;
    assert_eq!(code, "HTTP/1.1 207 Multi-Status");
    assert!(body.contains("job.en.srt"), "{body}");
    assert!(body.contains("job.mkv"), "{body}");

    assert_eq!(
        admin(addr, "POST", &path).await,
        ("HTTP/1.1 200 OK".to_owned(), stored)
    );
    let unknown = format!("/api/v1/files/{}/subtitle", ItemId::new());
    for method in ["GET", "POST"] {
        assert_eq!(
            admin(addr, method, &unknown).await,
            (
                "HTTP/1.1 404 Not Found".to_owned(),
                json!({"error": "not found"})
            )
        );
    }

    cancel.cancel();
    server.await.unwrap().unwrap();
}
