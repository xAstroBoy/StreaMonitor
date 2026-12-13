//! End-to-end tests against a real engine on an ephemeral port: SSDP reply,
//! Browse SOAP / DIDL, Range requests, live folder add/remove, and streaming a
//! file while it is still being written.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use strea_dlna::config::{Config, FolderConfig, LiveMode};
use strea_dlna::engine::{Engine, Running};
use strea_dlna::library::id_for;
use strea_dlna::metrics::{Health, Outcome, SsdpKind};

struct Server {
    engine: Arc<Engine>,
    running: Option<Running>,
    base: String,
}

impl Server {
    async fn start(folders: &[&Path], tweak: impl FnOnce(&mut Config)) -> Server {
        let mut cfg = Config { port: 0, ssdp: false, name: "Test Library".into(), ..Default::default() };
        cfg.streamonitor.enabled = false;
        cfg.folders = folders.iter().map(|p| FolderConfig { path: p.to_path_buf(), enabled: true }).collect();
        tweak(&mut cfg);
        let engine = Engine::new(cfg, None);
        let running = engine.start().await.expect("bind");
        let base = format!("http://127.0.0.1:{}", running.addr.port());
        let s = Server { engine, running: Some(running), base };
        s.wait_scanned().await;
        s
    }

    async fn wait_scanned(&self) {
        let t = Instant::now();
        while self.engine.library.folders().iter().any(|f| f.enabled && (!f.scanned || f.scanning)) {
            assert!(t.elapsed() < Duration::from_secs(20), "scan did not finish");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn stop(mut self) {
        if let Some(r) = self.running.take() {
            r.stop().await;
        }
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Blocking HTTP request on a worker thread (ureq), with 4xx/5xx returned as replies.
async fn http(method: &'static str, url: String, headers: Vec<(&'static str, String)>, body: Option<String>) -> Reply {
    tokio::task::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).build();
        let mut req = agent.request(method, &url);
        for (k, v) in &headers {
            req = req.set(k, v);
        }
        let res = match body {
            Some(b) => req.send_string(&b),
            None => req.call(),
        };
        let resp = match res {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => panic!("{method} {url}: {e}"),
        };
        let status = resp.status();
        let headers = resp.headers_names().into_iter().map(|n| (n.clone(), resp.header(&n).unwrap_or("").to_string())).collect();
        let mut body = Vec::new();
        // a deliberately aborted live stream ends with a transport error: keep what arrived
        let _ = resp.into_reader().read_to_end(&mut body);
        Reply { status, headers, body }
    })
    .await
    .unwrap()
}

async fn get(url: String) -> Reply {
    http("GET", url, vec![], None).await
}

async fn get_range(url: String, range: &str) -> Reply {
    http("GET", url, vec![("Range", range.to_string())], None).await
}

async fn browse(base: &str, id: &str, flag: &str, start: usize, count: usize) -> Reply {
    let body = format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>{id}</ObjectID><BrowseFlag>{flag}</BrowseFlag><Filter>*</Filter><StartingIndex>{start}</StartingIndex><RequestedCount>{count}</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#
    );
    http(
        "POST",
        format!("{base}/cd/control"),
        vec![("SOAPACTION", "\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\"".into()), ("Content-Type", "text/xml; charset=\"utf-8\"".into())],
        Some(body),
    )
    .await
}

/// The DIDL-Lite document inside a Browse response, un-escaped.
fn didl(reply: &Reply) -> String {
    let t = reply.text();
    let a = t.find("<Result>").expect("Result") + 8;
    let b = t.find("</Result>").unwrap();
    t[a..b].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&amp;", "&")
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

fn write(p: &Path, data: &[u8]) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

fn media_url(base: &str, path: &Path) -> String {
    format!("{base}/media/{}/{}", id_for(&path.to_string_lossy()), path.file_name().unwrap().to_string_lossy())
}

#[tokio::test(flavor = "multi_thread")]
async fn description_and_service_documents() {
    let d = tempfile::tempdir().unwrap();
    let s = Server::start(&[d.path()], |_| {}).await;
    let r = get(format!("{}/description.xml", s.base)).await;
    assert_eq!(r.status, 200);
    assert!(r.header("content-type").unwrap().starts_with("text/xml"));
    let t = r.text();
    assert!(t.contains("<friendlyName>Test Library</friendlyName>"));
    assert!(t.contains(&format!("<UDN>{}</UDN>", s.engine.uuid)));
    assert!(t.contains("<controlURL>/cd/control</controlURL>"));
    assert!(get(format!("{}/cd_scpd.xml", s.base)).await.text().contains("<name>Browse</name>"));
    assert!(get(format!("{}/cm_scpd.xml", s.base)).await.text().contains("<name>GetProtocolInfo</name>"));
    let cm = http("POST", format!("{}/cm/control", s.base), vec![("SOAPACTION", "\"urn:schemas-upnp-org:service:ConnectionManager:1#GetProtocolInfo\"".into())], Some(String::new())).await;
    assert!(cm.text().contains("http-get:*:video/x-matroska:*"));
    let st = get(format!("{}/api/status", s.base)).await;
    let v: serde_json::Value = serde_json::from_slice(&st.body).unwrap();
    assert_eq!(v["name"], "Test Library");
    assert_eq!(v["folders"][0]["scanned"], true);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn browse_soap_and_didl() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("Lib & Co");
    write(&root.join("b.mp4"), &pattern(1000));
    write(&root.join("a.mkv"), &pattern(2000));
    write(&root.join("Model").join("2025").join("May").join("03 show.mkv"), &pattern(10));
    write(&root.join("NoVideo").join("x.txt"), b"x");
    let s = Server::start(&[&root], |_| {}).await;
    let rid = id_for(&root.to_string_lossy());

    // root: the shared folder as a container
    let r = browse(&s.base, "0", "BrowseDirectChildren", 0, 50).await;
    assert_eq!(r.status, 200);
    let t = r.text();
    assert!(t.contains("<NumberReturned>1</NumberReturned>") && t.contains("<TotalMatches>1</TotalMatches>"));
    let x = didl(&r);
    assert!(x.starts_with("<DIDL-Lite ") && x.ends_with("</DIDL-Lite>"));
    assert!(x.contains(&format!(r#"<container id="{rid}" parentID="0" restricted="1" searchable="0"><dc:title>Lib &amp; Co</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#)));

    // children: folders first, then files, sorted; folders without video hidden
    let r = browse(&s.base, &rid, "BrowseDirectChildren", 0, 50).await;
    let x = didl(&r);
    assert!(r.text().contains("<TotalMatches>3</TotalMatches>"));
    let (model, a, b) = (x.find("<dc:title>Model<").unwrap(), x.find("<dc:title>a<").unwrap(), x.find("<dc:title>b<").unwrap());
    assert!(model < a && a < b, "{x}");
    assert!(!x.contains("NoVideo"));
    let a_path = root.join("a.mkv");
    let a_id = id_for(&a_path.to_string_lossy());
    assert!(x.contains(&format!(r#"<item id="{a_id}."#)));
    assert!(x.contains("<upnp:class>object.item.videoItem</upnp:class>"));
    assert!(x.contains(r#"protocolInfo="http-get:*:video/x-matroska:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000" size="2000""#), "{x}");
    assert!(x.contains(r#"protocolInfo="http-get:*:video/mp4:"#));
    // URLs use the address the client connected to
    assert!(x.contains(&format!("{}/media/{a_id}.", s.base)) && x.contains(&format!("{}/thumb/{a_id}.", s.base)));
    assert!(x.contains("/a.mkv</res>"));
    assert!(!x.contains("LIVE"));

    // paging
    let r = browse(&s.base, &rid, "BrowseDirectChildren", 1, 1).await;
    assert!(r.text().contains("<NumberReturned>1</NumberReturned>") && r.text().contains("<TotalMatches>3</TotalMatches>"));
    assert!(didl(&r).contains("<dc:title>a<") && !didl(&r).contains("<dc:title>b<"));

    // the recording date comes from the <model>/<year>/<Month>/<day> layout
    let may = id_for(&root.join("Model").join("2025").join("May").to_string_lossy());
    let x = didl(&browse(&s.base, &may, "BrowseDirectChildren", 0, 0).await);
    assert!(x.contains("<dc:date>2025-05-03T"), "{x}");

    // metadata: root, container (with parent), item
    let x = didl(&browse(&s.base, "0", "BrowseMetadata", 0, 0).await);
    assert!(x.contains(r#"<container id="0" parentID="-1""#) && x.contains("<dc:title>Test Library</dc:title>"));
    let model_id = id_for(&root.join("Model").to_string_lossy());
    let x = didl(&browse(&s.base, &model_id, "BrowseMetadata", 0, 0).await);
    assert!(x.contains(&format!(r#"<container id="{model_id}" parentID="{rid}""#)));
    let x = didl(&browse(&s.base, &a_id, "BrowseMetadata", 0, 0).await);
    assert!(x.contains(&format!(r#"<item id="{a_id}."#)) && x.contains(&format!(r#"parentID="{rid}""#)));

    // unknown object: UPnP error 701
    let r = browse(&s.base, &id_for(r"Q:\nope"), "BrowseDirectChildren", 0, 10).await;
    assert_eq!(r.status, 500);
    assert!(r.text().contains("<errorCode>701</errorCode>"));

    // the request shows up in the diagnostics with the client's last SOAP action
    let c = &s.engine.hub.clients()[0];
    assert!(c.last_soap.as_ref().unwrap().1.contains("Browse"), "{:?}", c.last_soap);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn range_requests_and_headers() {
    let d = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let data = pattern(3 * 1024 * 1024 + 123);
    let file = d.path().join("movie.mp4");
    write(&file, &data);
    write(&outside.path().join("secret.mkv"), b"secret");
    // a small chunk size so the body spans many chunks
    let s = Server::start(&[d.path()], |c| c.chunk_kib = 64).await;
    let url = media_url(&s.base, &file);
    let len = data.len();

    let r = get(url.clone()).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-length"), Some(len.to_string().as_str()));
    assert_eq!(r.header("content-type"), Some("video/mp4"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(r.header("transfermode.dlna.org"), Some("Streaming"));
    assert!(r.header("contentfeatures.dlna.org").unwrap().starts_with("DLNA.ORG_OP=01;"));
    assert!(r.header("last-modified").is_some());
    assert!(r.body == data, "full body differs");

    let r = get_range(url.clone(), "bytes=100-199").await;
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some(format!("bytes 100-199/{len}").as_str()));
    assert_eq!(r.header("content-length"), Some("100"));
    assert_eq!(r.body, &data[100..200]);

    let r = get_range(url.clone(), "bytes=1000000-").await;
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some(format!("bytes 1000000-{}/{len}", len - 1).as_str()));
    assert!(r.body == data[1_000_000..]);

    let r = get_range(url.clone(), "bytes=-500").await;
    assert_eq!((r.status, r.body.len()), (206, 500));
    assert_eq!(r.body, &data[len - 500..]);

    let r = get_range(url.clone(), &format!("bytes={}-{}", len - 10, len + 5000)).await;
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some(format!("bytes {}-{}/{len}", len - 10, len - 1).as_str()));

    let r = get_range(url.clone(), &format!("bytes={len}-")).await;
    assert_eq!(r.status, 416);
    assert_eq!(r.header("content-range"), Some(format!("bytes */{len}").as_str()));

    // HEAD: same headers, no body, and no stream is started
    let before = s.engine.hub.streams().len();
    let r = http("HEAD", url.clone(), vec![("Range", "bytes=0-".into())], None).await;
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-length"), Some(len.to_string().as_str()));
    assert!(r.body.is_empty());
    assert_eq!(s.engine.hub.streams().len(), before);

    // the short /media/{id} form works too; unknown ids and files outside the library do not
    assert_eq!(get(format!("{}/media/{}", s.base, id_for(&file.to_string_lossy()))).await.status, 200);
    assert_eq!(get(format!("{}/media/{}", s.base, id_for(&d.path().join("nope.mp4").to_string_lossy()))).await.status, 404);
    assert_eq!(get(media_url(&s.base, &outside.path().join("secret.mkv"))).await.status, 404);

    // every stream finished and was accounted byte-exactly
    let t = Instant::now();
    while s.engine.hub.active_streams() > 0 {
        assert!(t.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let streams = s.engine.hub.streams();
    let full = streams.iter().find(|x| x.range_start == 0 && x.range_end == Some(len as u64 - 1)).unwrap();
    assert_eq!(full.bytes_sent.load(std::sync::atomic::Ordering::Relaxed), len as u64);
    assert_eq!(full.outcome(), Outcome::Completed);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn folders_can_be_added_and_removed_while_running() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    write(&a.path().join("a.mkv"), &pattern(100));
    write(&b.path().join("b.mkv"), &pattern(200));
    let s = Server::start(&[a.path()], |_| {}).await;
    let b_file = b.path().join("b.mkv");
    let b_id = id_for(&b.path().to_string_lossy());

    assert!(didl(&browse(&s.base, "0", "BrowseDirectChildren", 0, 0).await).matches("<container ").count() == 1);
    assert_eq!(get(media_url(&s.base, &b_file)).await.status, 404);
    let update0 = s.engine.library.update_id();

    // add: visible and playable without a restart
    s.engine.add_folder(b.path()).unwrap();
    s.wait_scanned().await;
    assert_eq!(didl(&browse(&s.base, "0", "BrowseDirectChildren", 0, 0).await).matches("<container ").count(), 2);
    assert!(didl(&browse(&s.base, &b_id, "BrowseDirectChildren", 0, 0).await).contains("<dc:title>b</dc:title>"));
    assert_eq!(get(media_url(&s.base, &b_file)).await.body, pattern(200));
    assert!(s.engine.library.update_id() > update0);
    let sys = http("POST", format!("{}/cd/control", s.base), vec![("SOAPACTION", "\"urn:schemas-upnp-org:service:ContentDirectory:1#GetSystemUpdateID\"".into())], Some("<u:GetSystemUpdateID/>".into())).await;
    assert!(sys.text().contains(&format!("<Id>{}</Id>", s.engine.library.update_id())));

    // disable: hidden and not served
    s.engine.set_folder_enabled(b.path(), false);
    assert_eq!(didl(&browse(&s.base, "0", "BrowseDirectChildren", 0, 0).await).matches("<container ").count(), 1);
    assert_eq!(get(media_url(&s.base, &b_file)).await.status, 404);
    s.engine.set_folder_enabled(b.path(), true);
    assert_eq!(get(media_url(&s.base, &b_file)).await.status, 200);

    // remove
    assert!(s.engine.remove_folder(b.path()));
    assert_eq!(didl(&browse(&s.base, "0", "BrowseDirectChildren", 0, 0).await).matches("<container ").count(), 1);
    assert_eq!(browse(&s.base, &b_id, "BrowseDirectChildren", 0, 0).await.status, 500);
    assert_eq!(get(media_url(&s.base, &b_file)).await.status, 404);

    // the web admin form drives the same engine calls
    let form = format!("path={}", strea_dlna::didl::escape_data_string(&b.path().to_string_lossy()));
    let r = http("POST", format!("{}/admin/add", s.base), vec![("Content-Type", "application/x-www-form-urlencoded".into())], Some(form)).await;
    assert_eq!(r.status, 200, "follows the redirect back to the admin page");
    assert!(s.engine.config().has_folder(b.path()));
    s.stop().await;
}

/// Appends `chunks` blocks of `block` bytes every `every`, flushing each one.
fn spawn_writer(path: PathBuf, chunks: usize, block: usize, every: Duration) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let mut all = Vec::new();
        for i in 0..chunks {
            let data: Vec<u8> = (0..block).map(|j| ((i * 7 + j * 13) % 253) as u8).collect();
            f.write_all(&data).unwrap();
            f.flush().unwrap();
            all.extend_from_slice(&data);
            std::thread::sleep(every);
        }
        all
    })
}

/// Wait until the growth heuristic has noticed that `file` is being written.
async fn wait_live(s: &Server, file: &Path) {
    let t = Instant::now();
    while !s.engine.library.live.is_live(&file.to_string_lossy()) {
        assert!(t.elapsed() < Duration::from_secs(4), "growth was not detected");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn growing_file_is_followed_until_the_writer_stops() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("Model [SC]").join("recording.ts");
    let head = pattern(50_000);
    write(&file, &head);
    let s = Server::start(&[d.path()], |c| {
        c.live.idle_end_secs = 2;
        c.live.heuristic_secs = 3;
        c.stall_secs = 1;
        c.chunk_kib = 64;
    })
    .await;

    // the recorder keeps writing for ~5 s; growth is noticed by the 1 s poller
    let started = Instant::now();
    let writer = spawn_writer(file.clone(), 50, 20_000, Duration::from_millis(100));
    wait_live(&s, &file).await;

    // while it grows it is listed under "Live recordings" only, and players are told to refresh
    let dir_id = id_for(&d.path().join("Model [SC]").to_string_lossy());
    let before = s.engine.library.update_id();
    let t = Instant::now();
    let x = loop {
        let r = browse(&s.base, "!live", "BrowseDirectChildren", 0, 0).await;
        let x = didl(&r);
        if x.contains("<item ") {
            break x;
        }
        assert!(t.elapsed() < Duration::from_secs(4), "the live list stayed empty: {x}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(x.contains("<dc:title>● LIVE Model · recording</dc:title>"), "{x}");
    assert!(x.contains(".live-") && x.contains("recording.ts?live=1</res>"), "{x}");
    let during = s.engine.library.update_id();
    assert!(during > before || before > 1, "update id {before} -> {during}");
    let root = didl(&browse(&s.base, "0", "BrowseDirectChildren", 0, 0).await);
    assert!(root.contains("id=\"!live\"") && root.contains("Live recordings</dc:title>"), "{root}");
    let x = didl(&browse(&s.base, &dir_id, "BrowseDirectChildren", 0, 0).await);
    assert!(!x.contains("recording"), "a live file must not be mixed into its folder: {x}");

    // plain GET: no length, follows the tail
    let url = media_url(&s.base, &file);
    let client = tokio::spawn(get(url.clone()));

    // meanwhile a range inside what is already written is served exactly (virtual-size reply)
    let r = get_range(url.clone(), "bytes=1000-1999").await;
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some("bytes 1000-1999/1099511627776"));
    assert_eq!(r.body, &head[1000..2000]);

    let written = writer.join().unwrap();
    let writer_done = started.elapsed();
    // caught up with a recorder that went quiet: "waiting for new data", not a stall
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let live_stream = s.engine.hub.streams().into_iter().find(|x| x.range_end.is_none() && !x.is_finished()).expect("tail stream is still open");
    assert_eq!(live_stream.health(Duration::from_secs(1)), Health::WaitingForData);

    let reply = client.await.unwrap();
    let ended = started.elapsed();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-length"), None);
    assert_eq!(reply.header("transfer-encoding"), Some("chunked"));
    let mut expected = head.clone();
    expected.extend_from_slice(&written);
    assert_eq!(reply.body.len(), expected.len());
    assert!(reply.body == expected, "bytes differ");
    // the response ended only after the writer stopped (idle timeout 2 s), and did end
    assert!(ended >= writer_done + Duration::from_millis(1900), "ended {ended:?}, writer done {writer_done:?}");
    assert!(ended < writer_done + Duration::from_secs(8), "ended {ended:?}");
    assert_eq!(live_stream.outcome(), Outcome::RecordingEnded);
    assert!(live_stream.wait_time() >= Duration::from_secs(1));

    // once it stopped growing it is an ordinary file again
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = get(url).await;
    assert_eq!(r.header("content-length"), Some(expected.len().to_string().as_str()));
    // the folder is refreshed asynchronously (watcher / live poll): wait for it
    let mut x = String::new();
    for _ in 0..30 {
        x = didl(&browse(&s.base, &dir_id, "BrowseDirectChildren", 0, 0).await);
        if x.contains("recording.ts</res>") && !x.contains("LIVE") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(x.contains("recording.ts</res>") && !x.contains("LIVE"), "{x}");
    assert!(s.engine.library.update_id() > during, "players are told when a recording ends");
    let x = didl(&browse(&s.base, "!live", "BrowseDirectChildren", 0, 0).await);
    assert!(!x.contains("<item "), "{x}");

    // paused: nothing is served until resumed
    s.engine.set_paused(true).await;
    assert_eq!(browse(&s.base, "0", "BrowseDirectChildren", 0, 0).await.status, 503);
    s.engine.set_paused(false).await;
    assert_eq!(browse(&s.base, "0", "BrowseDirectChildren", 0, 0).await.status, 200);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn live_modes_and_seeking_players() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("rec.ts");
    let head = pattern(40_000);
    write(&file, &head);
    let s = Server::start(&[d.path()], |c| {
        c.live.idle_end_secs = 1;
        c.live.heuristic_secs = 3;
        c.live.mode = LiveMode::Auto;
    })
    .await;
    let writer = spawn_writer(file.clone(), 40, 10_000, Duration::from_millis(100));
    wait_live(&s, &file).await;
    let url = media_url(&s.base, &file);

    // a player that sends Range gets the fixed virtual size and the tail; the
    // connection is cut (not cleanly ended) when the recording stops
    let r = get_range(url.clone(), "bytes=0-").await;
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some("bytes 0-1099511627775/1099511627776"));
    assert_eq!(r.header("content-length"), Some("1099511627776"));
    let written = writer.join().unwrap();
    let mut expected = head.clone();
    expected.extend_from_slice(&written);
    assert!(r.body == expected, "got {} of {} bytes", r.body.len(), expected.len());

    // HEAD of a live file
    let h = http("HEAD", url.clone(), vec![], None).await;
    assert!(h.status == 200 && h.body.is_empty());
    assert_eq!(h.header("content-length"), Some("1099511627776"), "a probing player must not see an empty file");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ssdp_answers_msearch() {
    let hub = Arc::new(strea_dlna::metrics::Hub::new());
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let uuid = "uuid:11111111-2222-3333-4444-555555555555";
    let ssdp = strea_dlna::ssdp::Ssdp::start_on(free, std::net::Ipv4Addr::LOCALHOST, 8123, uuid, hub.clone()).await.unwrap();

    let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let search = |st: &str| format!("M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {st}\r\nUSER-AGENT: SKYBOX/1.0 UPnP/1.1\r\n\r\n");
    client.send_to(search("urn:schemas-upnp-org:device:MediaServer:1").as_bytes(), ("127.0.0.1", free)).await.unwrap();
    let mut buf = vec![0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buf)).await.expect("no SSDP reply").unwrap();
    let reply = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
    assert!(reply.contains("LOCATION: http://127.0.0.1:8123/description.xml\r\n"));
    assert!(reply.contains("ST: urn:schemas-upnp-org:device:MediaServer:1\r\n"));
    assert!(reply.contains(&format!("USN: {uuid}::urn:schemas-upnp-org:device:MediaServer:1\r\n")));
    assert!(reply.contains("CACHE-CONTROL: max-age=1800\r\n") && reply.contains("EXT:\r\n") && reply.ends_with("\r\n\r\n"));

    // ssdp:all -> one reply per target (4 types + the device uuid)
    client.send_to(search("ssdp:all").as_bytes(), ("127.0.0.1", free)).await.unwrap();
    let mut got = 0;
    while let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(700), client.recv_from(&mut buf)).await {
        got += 1;
    }
    assert_eq!(got, 5);

    // a search for something else is logged but not answered
    let mut events = hub.subscribe();
    client.send_to(search("urn:schemas-upnp-org:device:MediaRenderer:1").as_bytes(), ("127.0.0.1", free)).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(500), client.recv_from(&mut buf)).await.is_err());
    let mut ignored = false;
    while let Ok(e) = events.try_recv() {
        if let strea_dlna::metrics::Event::Ssdp(s) = e {
            ignored |= s.kind == SsdpKind::SearchIgnored;
        }
    }
    assert!(ignored);
    // the searching client is in the client table with its device name and last SSDP request
    let c = &hub.clients()[0];
    assert_eq!(c.device, "SKYBOX VR");
    assert!(c.last_ssdp.as_ref().unwrap().1.starts_with("M-SEARCH"));
    ssdp.shutdown().await;
}
