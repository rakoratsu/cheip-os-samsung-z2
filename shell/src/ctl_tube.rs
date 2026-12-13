//! CheipTube: Native Audio-First YouTube player built directly into cheip-shell.
//! Pure Rust InnerTube API + multi-threaded localhost chunked-Range M4A proxy +
//! 100% Offline M4A downloads + Collections (Koleksi) + Lock-Screen/TWS audio playback.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use slint::{ComponentHandle, Image, ModelRc, VecModel};

use crate::controller::{self, Shared};
use crate::{AppWindow, TubeColRow, TubeG, TubeRow};

const CATS: [(&str, &str); 7] = [
    ("Trending", "trending music hits"),
    ("Music", "popular music playlist"),
    ("Lofi", "lofi hip hop chill beats"),
    ("Podcast", "popular podcast episodes"),
    ("News", "world news live"),
    ("Acoustic", "acoustic chill music"),
    ("Focus", "ambient focus study music"),
];

const SPEEDS: [(f64, &str); 5] = [
    (0.75, "0.75x"),
    (1.0, "1x"),
    (1.25, "1.25x"),
    (1.5, "1.5x"),
    (2.0, "2x"),
];

const UA_WEB: &str = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36";
const UA_IOS_PRODUCER: &str = "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
const UA_VR: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";

#[derive(Clone, Serialize, Deserialize)]
struct TrackItem {
    vid: String,
    title: String,
    channel: String,
    #[serde(default)]
    dur: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct OfflineItem {
    vid: String,
    title: String,
    channel: String,
    #[serde(default)]
    dur: String,
    #[serde(default)]
    size_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Collection {
    id: String,
    name: String,
    #[serde(default)]
    items: Vec<TrackItem>,
}

#[derive(Default, Serialize, Deserialize)]
struct TubeDb {
    #[serde(default)]
    saved: Vec<TrackItem>, // legacy migration -> "fav" collection
    #[serde(default)]
    offline: Vec<OfflineItem>,
    #[serde(default)]
    collections: Vec<Collection>,
    #[serde(default)]
    history: Vec<TrackItem>,
}

#[cfg(feature = "native")]
struct ResolvedAudio {
    title: String,
    channel: String,
    /// Localhost proxy URL or HLS audio URL for GStreamer playback
    play_url: String,
    /// Direct upstream M4A URL (for pure-Rust chunked offline download without ffmpeg)
    direct_url: Option<String>,
    /// Optional HLS audio playlist URL (fallback if direct download ever hits 403)
    hls_url: Option<String>,
    direct_ua: String,
    direct_len: u64,
}

struct TubeState {
    db: TubeDb,
    feed: Vec<TrackItem>,
    queue: Vec<TrackItem>,
    q_pos: usize,
    cur_vid: String,
    pick_item: Option<TrackItem>,
    downloading: HashSet<String>,
    sp_idx: usize,
    load_gen: u64,
    feed_gen: u64,
}

impl Default for TubeState {
    fn default() -> Self {
        let mut db = load_db();
        ensure_db_defaults(&mut db);
        Self {
            db,
            feed: Vec::new(),
            queue: Vec::new(),
            q_pos: 0,
            cur_vid: String::new(),
            pick_item: None,
            downloading: HashSet::new(),
            sp_idx: 1,
            load_gen: 0,
            feed_gen: 0,
        }
    }
}

thread_local! {
    static STATE: RefCell<TubeState> = RefCell::new(TubeState::default());
}

static ACTIVE_GEN: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------- paths & persistence

fn db_path() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::files::home().join(".local/share"));
    base.join("cheip/tube.json")
}

fn offline_dir() -> PathBuf {
    let d = crate::files::home().join("Music/CheipTube");
    let _ = fs::create_dir_all(&d);
    d
}

fn offline_path(vid: &str) -> PathBuf {
    offline_dir().join(format!("{vid}.m4a"))
}

fn is_offline(vid: &str) -> bool {
    let p = offline_path(vid);
    fs::metadata(&p).map(|m| m.len() > 4096).unwrap_or(false)
}

fn thumb_dir() -> PathBuf {
    let d = crate::media::cache_dir().with_file_name("tube");
    let _ = fs::create_dir_all(&d);
    d
}

fn thumb_path(vid: &str) -> PathBuf {
    thumb_dir().join(format!("{vid}.png"))
}

fn load_db() -> TubeDb {
    fs::read_to_string(db_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn ensure_db_defaults(db: &mut TubeDb) {
    if !db.collections.iter().any(|c| c.id == "fav") {
        db.collections.insert(
            0,
            Collection {
                id: "fav".into(),
                name: "Favorites".into(),
                items: Vec::new(),
            },
        );
    }
    if !db.saved.is_empty() {
        if let Some(fav) = db.collections.iter_mut().find(|c| c.id == "fav") {
            for item in db.saved.drain(..) {
                if !fav.items.iter().any(|x| x.vid == item.vid) {
                    fav.items.push(item);
                }
            }
        }
    }
    // Reconcile offline records with actual files on disk
    db.offline.retain(|o| {
        let p = offline_path(&o.vid);
        fs::metadata(&p).map(|m| m.len() > 4096).unwrap_or(false)
    });
    for o in &mut db.offline {
        if o.size_bytes == 0 {
            o.size_bytes = fs::metadata(offline_path(&o.vid)).map(|m| m.len()).unwrap_or(0);
        }
    }
}

fn save_db(db: &TubeDb) {
    let p = db_path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string_pretty(db) {
        let tmp = p.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(tmp, p);
        }
    }
}

fn fmt_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn row_of(v: &TrackItem, cur_vid: &str, downloading: &HashSet<String>) -> TubeRow {
    let p = thumb_path(&v.vid);
    let (thumb, has_thumb) = if p.exists() {
        match Image::load_from_path(&p) {
            Ok(im) => (im, true),
            Err(_) => (Image::default(), false),
        }
    } else {
        (Image::default(), false)
    };
    TubeRow {
        vid: v.vid.clone().into(),
        title: v.title.clone().into(),
        channel: v.channel.clone().into(),
        dur: v.dur.clone().into(),
        thumb,
        has_thumb,
        offline: is_offline(&v.vid),
        downloading: downloading.contains(&v.vid),
        playing: !cur_vid.is_empty() && cur_vid == v.vid,
    }
}

fn push_all_lists(ui: &AppWindow) {
    let g = ui.global::<TubeG>();
    let open_col = g.get_open_col_id().to_string();
    let pick_vid = g.get_pick_vid().to_string();

    let (feed, offline, history, cols, col_items, col_name, off_sum) = STATE.with(|s| {
        let s = s.borrow();
        let cur = s.cur_vid.as_str();
        let dl = &s.downloading;

        let feed: Vec<TubeRow> = s.feed.iter().map(|v| row_of(v, cur, dl)).collect();
        let offline: Vec<TubeRow> = s
            .db
            .offline
            .iter()
            .map(|o| {
                row_of(
                    &TrackItem {
                        vid: o.vid.clone(),
                        title: o.title.clone(),
                        channel: o.channel.clone(),
                        dur: o.dur.clone(),
                    },
                    cur,
                    dl,
                )
            })
            .collect();
        let history: Vec<TubeRow> = s.db.history.iter().map(|v| row_of(v, cur, dl)).collect();

        let cols: Vec<TubeColRow> = s
            .db
            .collections
            .iter()
            .map(|c| {
                let off_n = c.items.iter().filter(|x| is_offline(&x.vid)).count() as i32;
                let has_item = !pick_vid.is_empty() && c.items.iter().any(|x| x.vid == pick_vid);
                TubeColRow {
                    id: c.id.clone().into(),
                    name: c.name.clone().into(),
                    count: c.items.len() as i32,
                    offline_count: off_n,
                    has_item,
                }
            })
            .collect();

        let (col_name, col_items) = if let Some(c) = s.db.collections.iter().find(|c| c.id == open_col) {
            (
                c.name.clone(),
                c.items.iter().map(|v| row_of(v, cur, dl)).collect::<Vec<TubeRow>>(),
            )
        } else {
            (String::new(), Vec::new())
        };

        let total_b: u64 = s.db.offline.iter().map(|o| o.size_bytes).sum();
        let off_sum = if s.db.offline.is_empty() {
            "No offline audio yet".to_string()
        } else {
            format!("{} saved track(s) · {}", s.db.offline.len(), fmt_size(total_b))
        };

        (feed, offline, history, cols, col_items, col_name, off_sum)
    });

    g.set_feed(ModelRc::new(VecModel::from(feed)));
    g.set_offline_list(ModelRc::new(VecModel::from(offline)));
    g.set_history(ModelRc::new(VecModel::from(history)));
    g.set_collections(ModelRc::new(VecModel::from(cols)));
    g.set_col_items(ModelRc::new(VecModel::from(col_items)));
    g.set_open_col_name(col_name.into());
    g.set_offline_summary(off_sum.into());
}

// ---------------------------------------------------------------- IPv4-first HTTP & chunked-Range proxy

#[cfg(feature = "native")]
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(16))
        .resolver(|addr: &str| {
            let mut addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
            addrs.sort_by_key(|a| if a.is_ipv4() { 0 } else { 1 });
            Ok(addrs)
        })
        .build()
}

#[cfg(feature = "native")]
#[derive(Clone)]
struct ProxyStream {
    url: String,
    ua: String,
    mime: String,
    len: u64,
}

#[cfg(feature = "native")]
static STREAM_STORE: OnceLock<Mutex<VecDeque<(String, ProxyStream)>>> = OnceLock::new();
#[cfg(feature = "native")]
static PROXY_PORT: OnceLock<u16> = OnceLock::new();
#[cfg(feature = "native")]
static PROXY_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "native")]
fn parse_range_header(req: &str, total: u64) -> Option<(u64, Option<u64>)> {
    for line in req.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else { continue };
        if k.trim().eq_ignore_ascii_case("range") {
            let spec = v.trim().strip_prefix("bytes=")?;
            let first = spec.split(',').next()?.trim();
            let (a, b) = first.split_once('-')?;
            if a.is_empty() {
                let suffix = b.trim().parse::<u64>().ok()?;
                if total > 0 && suffix > 0 {
                    return Some((total.saturating_sub(suffix), Some(total - 1)));
                }
                return None;
            }
            let start = a.trim().parse::<u64>().ok()?;
            let end = if b.trim().is_empty() { None } else { b.trim().parse::<u64>().ok() };
            return Some((start, end));
        }
    }
    None
}

#[cfg(feature = "native")]
fn probe_stream_len(ps: &ProxyStream) -> u64 {
    if ps.len > 0 {
        return ps.len;
    }
    let Ok(r) = agent()
        .get(&ps.url)
        .set("User-Agent", &ps.ua)
        .set("Range", "bytes=0-0")
        .call()
    else {
        return 0;
    };
    if let Some(cr) = r.header("Content-Range") {
        if let Some((_, tot)) = cr.rsplit_once('/') {
            if let Ok(n) = tot.trim().parse::<u64>() {
                return n;
            }
        }
    }
    r.header("Content-Length")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(feature = "native")]
fn serve_proxy_stream(s: &mut std::net::TcpStream, method: &str, req: &str, ps: &ProxyStream) {
    let _ = s.set_write_timeout(Some(Duration::from_secs(20)));
    let total = probe_stream_len(ps);
    let range = parse_range_header(req, total);
    let (start, end, is_partial) = match range {
        Some((st, en)) => {
            if total > 0 && st >= total {
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
                return;
            }
            let resolved_end = match (en, total) {
                (Some(e), t) if t > 0 => Some(e.min(t - 1)),
                (Some(e), _) => Some(e),
                (None, t) if t > 0 => Some(t - 1),
                (None, _) => None,
            };
            (st, resolved_end, true)
        }
        None => (0, if total > 0 { Some(total - 1) } else { None }, false),
    };

    let mut hdr = String::new();
    hdr.push_str(if is_partial { "HTTP/1.1 206 Partial Content\r\n" } else { "HTTP/1.1 200 OK\r\n" });
    hdr.push_str(&format!("Content-Type: {}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\n", ps.mime));
    if let Some(e) = end {
        let clen = e.saturating_sub(start) + 1;
        if is_partial && total > 0 {
            hdr.push_str(&format!("Content-Range: bytes {start}-{e}/{total}\r\n"));
        }
        hdr.push_str(&format!("Content-Length: {clen}\r\n"));
    }
    hdr.push_str("Connection: close\r\n\r\n");
    if s.write_all(hdr.as_bytes()).is_err() || method == "HEAD" {
        return;
    }

    const CHUNK: u64 = 512 * 1024;
    let ag = agent();
    let mut cur = start;
    let mut copy_buf = [0u8; 16384];
    loop {
        if let Some(e) = end {
            if cur > e {
                break;
            }
        }
        let hi = match end {
            Some(e) => (cur + CHUNK - 1).min(e),
            None => cur + CHUNK - 1,
        };
        let range_hdr = format!("bytes={cur}-{hi}");
        let mut resp_opt = None;
        for attempt in 0..2 {
            match ag
                .get(&ps.url)
                .set("User-Agent", &ps.ua)
                .set("Range", &range_hdr)
                .call()
            {
                Ok(r) => {
                    resp_opt = Some(r);
                    break;
                }
                Err(_) if attempt == 0 => std::thread::sleep(Duration::from_millis(120)),
                Err(_) => break,
            }
        }
        let Some(resp) = resp_opt else { break };
        let mut reader = resp.into_reader();
        let mut chunk_read = 0u64;
        loop {
            match reader.read(&mut copy_buf) {
                Ok(0) => break,
                Ok(n) => {
                    if s.write_all(&copy_buf[..n]).is_err() {
                        return;
                    }
                    chunk_read += n as u64;
                }
                Err(_) => break,
            }
        }
        if chunk_read == 0 {
            break;
        }
        let expected = hi - cur + 1;
        cur += chunk_read;
        if end.is_none() && chunk_read < expected {
            break;
        }
    }
}

#[cfg(feature = "native")]
fn handle_http_client(mut s: std::net::TcpStream) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    let mut req_buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    while req_buf.len() < 4096 {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                req_buf.extend_from_slice(&tmp[..n]);
                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if req_buf.is_empty() {
        return;
    }
    let req = String::from_utf8_lossy(&req_buf);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/").split('?').next().unwrap_or("/");
    let key = path.trim_start_matches('/');

    let ps = STREAM_STORE
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .ok()
        .and_then(|g| g.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()));
    if let Some(ps) = ps {
        serve_proxy_stream(&mut s, method, &req, &ps);
        return;
    }
    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
}

#[cfg(feature = "native")]
fn ensure_proxy_server() -> u16 {
    let _ = STREAM_STORE.get_or_init(|| Mutex::new(VecDeque::new()));
    *PROXY_PORT.get_or_init(|| {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(_) => return 0,
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || handle_http_client(stream));
            }
        });
        port
    })
}

#[cfg(feature = "native")]
fn register_stream(url: String, ua: &str, mime: &str, len: u64) -> Option<String> {
    let port = ensure_proxy_server();
    if port == 0 {
        return None;
    }
    let id = PROXY_SEQ.fetch_add(1, Ordering::Relaxed);
    let key = format!("stream/{id}");
    if let Ok(mut g) = STREAM_STORE.get_or_init(|| Mutex::new(VecDeque::new())).lock() {
        g.push_back((
            key.clone(),
            ProxyStream {
                url,
                ua: ua.to_string(),
                mime: mime.to_string(),
                len,
            },
        ));
        while g.len() > 48 {
            g.pop_front();
        }
    }
    Some(format!("http://127.0.0.1:{port}/{key}"))
}

// ---------------------------------------------------------------- YouTube InnerTube API (Audio-First)

#[cfg(feature = "native")]
static VISITOR: OnceLock<Mutex<Option<String>>> = OnceLock::new();

#[cfg(feature = "native")]
fn yt_post(endpoint: &str, mut body: Value, client: Value, ua: &str, vd: Option<&str>) -> Result<Value, String> {
    let mut ctx = client;
    if let (Some(v), Some(obj)) = (vd, ctx.as_object_mut()) {
        obj.insert("visitorData".into(), json!(v));
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("context".into(), json!({ "client": ctx }));
    }
    let url = format!("https://www.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false");
    let mut req = agent()
        .post(&url)
        .set("Content-Type", "application/json")
        .set("User-Agent", ua);
    if let Some(v) = vd {
        req = req.set("X-Goog-Visitor-Id", v);
    }
    let resp = req.send_json(body).map_err(|e| e.to_string())?;
    let val: Value = resp.into_json().map_err(|e| e.to_string())?;
    if endpoint != "player" {
        if let Some(v) = val.pointer("/responseContext/visitorData").and_then(|x| x.as_str()) {
            if let Ok(mut g) = VISITOR.get_or_init(|| Mutex::new(None)).lock() {
                *g = Some(v.to_string());
            }
        }
    }
    Ok(val)
}

#[cfg(feature = "native")]
fn ensure_visitor(force_refresh: bool) -> Option<String> {
    if !force_refresh {
        if let Some(v) = VISITOR.get_or_init(|| Mutex::new(None)).lock().ok().and_then(|g| g.clone()) {
            return Some(v);
        }
    }
    let client = json!({
        "clientName": "WEB",
        "clientVersion": "2.20251201.00.00",
        "hl": "id",
        "gl": "ID"
    });
    let _ = yt_post("search", json!({ "query": "musik" }), client, UA_WEB, None);
    VISITOR.get_or_init(|| Mutex::new(None)).lock().ok().and_then(|g| g.clone())
}

#[cfg(feature = "native")]
fn yt_text(v: Option<&Value>) -> String {
    let Some(v) = v else { return String::new() };
    if let Some(s) = v.get("simpleText").and_then(|x| x.as_str()) {
        return s.to_string();
    }
    if let Some(arr) = v.get("runs").and_then(|x| x.as_array()) {
        let mut out = String::new();
        for r in arr {
            if let Some(t) = r.get("text").and_then(|x| x.as_str()) {
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

#[cfg(feature = "native")]
fn walk_video_renderers(val: &Value, out: &mut Vec<TrackItem>, seen: &mut HashSet<String>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            for key in ["videoRenderer", "compactVideoRenderer"] {
                if let Some(vr) = map.get(key) {
                    if let Some(vid) = vr.get("videoId").and_then(|x| x.as_str()) {
                        if vid.len() == 11 && seen.insert(vid.to_string()) {
                            let title = yt_text(vr.get("title"));
                            let channel = {
                                let a = yt_text(vr.get("ownerText"));
                                if !a.is_empty() {
                                    a
                                } else {
                                    let b = yt_text(vr.get("shortBylineText"));
                                    if !b.is_empty() { b } else { yt_text(vr.get("longBylineText")) }
                                }
                            };
                            let dur = {
                                let d = yt_text(vr.get("lengthText"));
                                if d.is_empty() { "LIVE".to_string() } else { d }
                            };
                            if !title.is_empty() {
                                out.push(TrackItem { vid: vid.to_string(), title, channel, dur });
                            }
                        }
                    }
                    return;
                }
            }
            for v in map.values() {
                walk_video_renderers(v, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                walk_video_renderers(v, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

#[cfg(feature = "native")]
fn yt_search(query: &str) -> Result<Vec<TrackItem>, String> {
    let client = json!({
        "clientName": "WEB",
        "clientVersion": "2.20251201.00.00",
        "hl": "id",
        "gl": "ID"
    });
    let val = yt_post("search", json!({ "query": query }), client, UA_WEB, None)?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    walk_video_renderers(&val, &mut out, &mut seen, 25);
    Ok(out)
}

#[cfg(feature = "native")]
fn extract_attr<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

#[cfg(feature = "native")]
fn parse_hls_audio(hls_url: &str, ua: &str) -> Option<String> {
    let text = agent()
        .get(hls_url)
        .set("User-Agent", ua)
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let mut best: Option<(u32, String)> = None;
    for ln in text.lines() {
        if ln.starts_with("#EXT-X-MEDIA:") && ln.contains("TYPE=AUDIO") {
            let Some(u) = extract_attr(ln, "URI") else { continue };
            let gid = extract_attr(ln, "GROUP-ID").unwrap_or("");
            let score = if gid == "234" { 100 } else if gid == "233" { 80 } else if ln.contains("DEFAULT=YES") { 60 } else { 40 };
            if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                best = Some((score, u.to_string()));
            }
        }
    }
    best.map(|(_, u)| u)
}

#[cfg(feature = "native")]
fn pick_direct_audio(resp: &Value) -> Option<(String, String, u64)> {
    let fmts = resp.pointer("/streamingData/adaptiveFormats")?.as_array()?;
    let mut best: Option<(u32, String, String, u64)> = None;
    for f in fmts {
        let Some(url) = f.get("url").and_then(|x| x.as_str()) else { continue };
        let mime = f.get("mimeType").and_then(|x| x.as_str()).unwrap_or("");
        if !mime.starts_with("audio/mp4") {
            continue;
        }
        let itag = f.get("itag").and_then(|x| x.as_u64()).unwrap_or(0);
        let clen = f
            .get("contentLength")
            .and_then(|x| x.as_str())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let score = match itag {
            140 => 1000, // 128k AAC-LC M4A
            139 => 800,  // 48k HE-AAC M4A
            _ => 500,
        };
        if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
            best = Some((score, "audio/mp4".to_string(), url.to_string(), clen));
        }
    }
    best.map(|(_, mime, url, clen)| (mime, url, clen))
}

#[cfg(feature = "native")]
fn fetch_player_pair(vid: &str, vd: Option<String>) -> (Option<Value>, Option<Value>) {
    let vid_a = vid.to_string();
    let vid_b = vid.to_string();
    let vd_a = vd.clone();
    let vd_b = vd;

    // Primary: IOS_PRODUCER (returns direct itag 140/139 M4A + HLS without 1MB 403 cap!)
    let h_iosp = std::thread::spawn(move || {
        let client = json!({
            "clientName": "IOS_PRODUCER",
            "clientVersion": "0.147.945",
            "deviceMake": "Apple",
            "deviceModel": "iPhone16,2",
            "osName": "iPhone",
            "osVersion": "18.3.2.22D82",
            "hl": "id",
            "gl": "ID"
        });
        yt_post(
            "player",
            json!({ "videoId": vid_a, "contentCheckOk": true, "racyCheckOk": true }),
            client,
            UA_IOS_PRODUCER,
            vd_a.as_deref(),
        )
        .ok()
    });
    // Secondary fallback: ANDROID_VR
    let h_vr = std::thread::spawn(move || {
        let client = json!({
            "clientName": "ANDROID_VR",
            "clientVersion": "1.65.10",
            "deviceMake": "Oculus",
            "deviceModel": "Quest 3",
            "androidSdkVersion": 32,
            "osName": "Android",
            "osVersion": "12L",
            "hl": "id",
            "gl": "ID"
        });
        yt_post(
            "player",
            json!({ "videoId": vid_b, "contentCheckOk": true, "racyCheckOk": true }),
            client,
            UA_VR,
            vd_b.as_deref(),
        )
        .ok()
    });
    (h_iosp.join().ok().flatten(), h_vr.join().ok().flatten())
}

#[cfg(feature = "native")]
fn yt_resolve_audio(vid: &str) -> Result<ResolvedAudio, String> {
    let vd = ensure_visitor(false);
    let (mut r_iosp, mut r_vr) = fetch_player_pair(vid, vd);

    let need_refresh = r_iosp
        .as_ref()
        .and_then(|r| r.pointer("/playabilityStatus/status"))
        .and_then(|x| x.as_str())
        != Some("OK");
    if need_refresh {
        if let Some(fresh) = ensure_visitor(true) {
            let (ri2, rv2) = fetch_player_pair(vid, Some(fresh));
            if ri2.is_some() { r_iosp = ri2; }
            if rv2.is_some() { r_vr = rv2; }
        }
    }

    let det = r_iosp
        .as_ref()
        .and_then(|r| r.get("videoDetails"))
        .or_else(|| r_vr.as_ref().and_then(|r| r.get("videoDetails")));
    let title = det.and_then(|d| d.get("title")).and_then(|x| x.as_str()).unwrap_or("YouTube Audio").to_string();
    let channel = det.and_then(|d| d.get("author")).and_then(|x| x.as_str()).unwrap_or("").to_string();

    let hls_manifest = r_iosp
        .as_ref()
        .and_then(|r| r.pointer("/streamingData/hlsManifestUrl"))
        .and_then(|x| x.as_str())
        .map(|u| (u, UA_IOS_PRODUCER))
        .or_else(|| {
            r_vr.as_ref()
                .and_then(|r| r.pointer("/streamingData/hlsManifestUrl"))
                .and_then(|x| x.as_str())
                .map(|u| (u, UA_VR))
        });

    // Prefer IOS_PRODUCER direct M4A (itag 140/139) -> full-speed chunked Range without 1MB 403 cap!
    let direct = r_iosp
        .as_ref()
        .and_then(pick_direct_audio)
        .map(|(m, u, l)| (m, u, l, UA_IOS_PRODUCER))
        .or_else(|| r_vr.as_ref().and_then(pick_direct_audio).map(|(m, u, l)| (m, u, l, UA_VR)));

    if let Some((mime, url, clen, ua)) = direct {
        if let Some(local_url) = register_stream(url.clone(), ua, &mime, clen) {
            let hls_audio = hls_manifest.and_then(|(hu, hua)| parse_hls_audio(hu, hua).or_else(|| Some(hu.to_string())));
            return Ok(ResolvedAudio {
                title,
                channel,
                play_url: local_url,
                direct_url: Some(url),
                hls_url: hls_audio,
                direct_ua: ua.to_string(),
                direct_len: clen,
            });
        }
    }

    // Fallback: HLS audio track (for live streams or videos without adaptiveFormats URLs)
    if let Some((hu, ua)) = hls_manifest {
        let play_url = parse_hls_audio(hu, ua).unwrap_or_else(|| hu.to_string());
        return Ok(ResolvedAudio {
            title,
            channel,
            play_url: play_url.clone(),
            direct_url: None,
            hls_url: Some(play_url),
            direct_ua: ua.to_string(),
            direct_len: 0,
        });
    }

    let reason = r_iosp
        .as_ref()
        .and_then(|r| r.pointer("/playabilityStatus/reason"))
        .and_then(|x| x.as_str())
        .or_else(|| r_vr.as_ref().and_then(|r| r.pointer("/playabilityStatus/reason")).and_then(|x| x.as_str()))
        .unwrap_or("Audio unavailable or restricted");
    Err(reason.to_string())
}

#[cfg(feature = "native")]
fn ensure_thumb_sync(vid: &str) {
    let dst = thumb_path(vid);
    if dst.exists() {
        return;
    }
    let url = format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg");
    if let Ok(r) = agent().get(&url).call() {
        let mut bytes = Vec::new();
        if r.into_reader().take(600_000).read_to_end(&mut bytes).is_ok() {
            if let Ok(im) = image::load_from_memory(&bytes) {
                let _ = im.thumbnail(192, 108).to_rgb8().save(&dst);
            }
        }
    }
}

#[cfg(feature = "native")]
fn fetch_thumbs(ui: &AppWindow, vids: Vec<String>) {
    let missing: Vec<String> = vids.into_iter().filter(|v| !thumb_path(v).exists()).take(18).collect();
    if missing.is_empty() {
        return;
    }
    let w = ui.as_weak();
    crate::bg(move || {
        let mut any = false;
        for (idx, vid) in missing.iter().enumerate() {
            ensure_thumb_sync(vid);
            if thumb_path(vid).exists() {
                any = true;
            }
            if any && (idx % 4 == 3 || idx + 1 == missing.len()) {
                let w2 = w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w2.upgrade() {
                        push_all_lists(&ui);
                    }
                });
            }
        }
    });
}

#[cfg(not(feature = "native"))]
fn fetch_thumbs(_ui: &AppWindow, _vids: Vec<String>) {}

// ---------------------------------------------------------------- Playback (100% Audio-First via ctl_audio)

fn play_track_at(ui: &AppWindow, queue: Vec<TrackItem>, idx: usize) {
    let Some(item) = queue.get(idx).cloned() else { return };

    let gen = STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.load_gen += 1;
        s.queue = queue;
        s.q_pos = idx;
        s.cur_vid = item.vid.clone();
        // Record in history (newest first, max 60)
        s.db.history.retain(|x| x.vid != item.vid);
        s.db.history.insert(0, item.clone());
        s.db.history.truncate(60);
        save_db(&s.db);
        s.load_gen
    });
    ACTIVE_GEN.store(gen, Ordering::Release);

    let g = ui.global::<TubeG>();
    g.set_cur_vid(item.vid.clone().into());
    g.set_cur_title(item.title.clone().into());
    g.set_cur_channel(item.channel.clone().into());

    let local_p = offline_path(&item.vid);
    let art_p = thumb_path(&item.vid);
    let art_opt = art_p.exists().then_some(art_p);

    // Offline-first: if downloaded locally, play instantaneously with ZERO internet!
    if is_offline(&item.vid) {
        g.set_cur_offline(true);
        g.set_cur_resolving(false);
        let sub = if item.channel.is_empty() { "Offline".to_string() } else { format!("{} · Offline", item.channel) };
        crate::ctl_audio::play_tube_local(ui, &local_p, &item.title, &sub, art_opt);
        let rate = STATE.with(|s| SPEEDS[s.borrow().sp_idx].0);
        if (rate - 1.0).abs() > 0.05 {
            crate::ctl_audio::set_rate(rate);
        }
        push_all_lists(ui);
        return;
    }

    // Online audio-only stream via chunked-Range proxy
    g.set_cur_offline(false);
    g.set_cur_resolving(true);
    push_all_lists(ui);

    #[cfg(feature = "native")]
    {
        let w = ui.as_weak();
        let vid = item.vid.clone();
        let title_fb = item.title.clone();
        let ch_fb = item.channel.clone();
        crate::bg(move || {
            ensure_thumb_sync(&vid);
            let res = yt_resolve_audio(&vid);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = w.upgrade() else { return };
                if ACTIVE_GEN.load(Ordering::Acquire) != gen {
                    return;
                }
                let g = ui.global::<TubeG>();
                g.set_cur_resolving(false);
                match res {
                    Ok(aud) => {
                        let title = if aud.title.is_empty() { title_fb } else { aud.title };
                        let ch = if aud.channel.is_empty() { ch_fb } else { aud.channel };
                        g.set_cur_title(title.clone().into());
                        g.set_cur_channel(ch.clone().into());
                        let tp = thumb_path(&vid);
                        let art_local = tp.exists().then_some(tp);
                        let thumb_url = format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg");
                        crate::ctl_audio::play_tube(&ui, &aud.play_url, &title, &ch, Some(&thumb_url), art_local, 0);
                        let rate = STATE.with(|s| SPEEDS[s.borrow().sp_idx].0);
                        if (rate - 1.0).abs() > 0.05 {
                            crate::ctl_audio::set_rate(rate);
                        }
                        push_all_lists(&ui);
                    }
                    Err(e) => {
                        controller::toast(&ui, &format!("Playback failed: {}", e.chars().take(64).collect::<String>()));
                    }
                }
            });
        });
    }
}

/// Called by ctl_audio when the current CheipTube audio track finishes
pub fn on_audio_eos(ui: &AppWindow) {
    let g = ui.global::<TubeG>();
    if g.get_loop_on() {
        crate::ctl_audio::replay_current();
        return;
    }
    if g.get_auto_next() {
        on_audio_step(ui, 1);
    }
}

/// Called by ctl_audio when user presses Next / Prev on Lock Screen, Shade, or NowFull
pub fn on_audio_step(ui: &AppWindow, step: i32) {
    let next = STATE.with(|s| {
        let s = s.borrow();
        if s.queue.is_empty() {
            return None;
        }
        let n = s.queue.len() as i32;
        let idx = (s.q_pos as i32 + step).rem_euclid(n) as usize;
        Some((s.queue.clone(), idx))
    });
    if let Some((q, idx)) = next {
        play_track_at(ui, q, idx);
    }
}

/// Audio already runs in Cheip OS's global background player (Lock Screen + TWS + Screen Off),
/// so leaving CheipTube never needs to interrupt playback.
pub fn on_leave(_ui: &AppWindow) {}

// ---------------------------------------------------------------- Offline M4A Downloader (pure Rust chunked!)

#[cfg(feature = "native")]
fn download_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .resolver(|addr: &str| {
            let mut addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
            addrs.sort_by_key(|a| if a.is_ipv4() { 0 } else { 1 });
            Ok(addrs)
        })
        .build()
}

#[cfg(feature = "native")]
fn download_direct_m4a(vid: &str, title: &str, url: &str, ua: &str, total_len: u64, dst: &PathBuf) -> Result<u64, String> {
    let part = dst.with_extension("m4a.part");
    let mut f = fs::File::create(&part).map_err(|e| e.to_string())?;
    let total = if total_len > 0 {
        total_len
    } else {
        probe_stream_len(&ProxyStream {
            url: url.to_string(),
            ua: ua.to_string(),
            mime: "audio/mp4".into(),
            len: 0,
        })
    };

    const CHUNK: u64 = 512 * 1024;
    let ag = download_agent();
    let mut cur = 0u64;
    let mut chunk_buf: Vec<u8> = Vec::with_capacity(CHUNK as usize);
    let mut last_pct = 0i32;

    loop {
        if total > 0 && cur >= total {
            break;
        }
        let hi = if total > 0 { (cur + CHUNK - 1).min(total - 1) } else { cur + CHUNK - 1 };
        let range_hdr = format!("bytes={cur}-{hi}");
        let mut last_err = String::new();
        let mut got_chunk = false;

        // Buffer each 512KB chunk before writing to disk so transient Wi-Fi drops
        // retry cleanly without corrupting or discarding the partial download!
        for attempt in 0..4 {
            chunk_buf.clear();
            match ag.get(url).set("User-Agent", ua).set("Range", &range_hdr).call() {
                Ok(resp) => {
                    let mut reader = resp.into_reader();
                    match reader.read_to_end(&mut chunk_buf) {
                        Ok(_) => {
                            got_chunk = true;
                            break;
                        }
                        Err(e) => {
                            last_err = e.to_string();
                        }
                    }
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
            if attempt < 3 {
                std::thread::sleep(Duration::from_millis(350 * (attempt as u64 + 1)));
            }
        }
        if !got_chunk {
            let _ = fs::remove_file(&part);
            return Err(last_err);
        }
        if chunk_buf.is_empty() {
            break;
        }
        f.write_all(&chunk_buf).map_err(|e| {
            let _ = fs::remove_file(&part);
            e.to_string()
        })?;
        let chunk_read = chunk_buf.len() as u64;
        let expected = hi - cur + 1;
        cur += chunk_read;
        if total > 0 {
            let pct = ((cur * 100) / total).min(100) as i32;
            if pct >= last_pct + 10 || pct == 100 {
                last_pct = pct;
                let short: String = title.chars().take(34).collect();
                controller::work_notif(
                    &format!("tube-dl-{vid}"),
                    "tube",
                    "Offline Download",
                    &format!("{short} ({pct}%)"),
                    Some(pct as f32 / 100.0),
                );
            }
        }
        if total == 0 && chunk_read < expected {
            break;
        }
    }
    f.flush().map_err(|e| e.to_string())?;
    drop(f);
    let sz = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if sz < 4096 {
        let _ = fs::remove_file(&part);
        return Err("Audio file too small or corrupt".into());
    }
    fs::rename(&part, dst).map_err(|e| e.to_string())?;
    Ok(sz)
}

#[cfg(feature = "native")]
fn download_hls_m4a(hls_url: &str, ua: &str, dst: &PathBuf) -> Result<u64, String> {
    let part = dst.with_extension("m4a.part");
    let out = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-user_agent",
            ua,
            "-i",
            hls_url,
            "-vn",
            "-c:a",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() && fs::metadata(&part).map(|m| m.len() > 4096).unwrap_or(false) {
        fs::rename(&part, dst).map_err(|e| e.to_string())?;
        Ok(fs::metadata(dst).map(|m| m.len()).unwrap_or(0))
    } else {
        let _ = fs::remove_file(&part);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.lines().next().unwrap_or("ffmpeg HLS download failed");
        Err(detail.to_string())
    }
}

#[cfg(feature = "native")]
fn start_download_item(ui: &AppWindow, item: TrackItem, quiet_toast: bool) {
    if is_offline(&item.vid) {
        if !quiet_toast {
            controller::toast(ui, "Already saved offline");
        }
        return;
    }
    let already = STATE.with(|s| !s.borrow_mut().downloading.insert(item.vid.clone()));
    if already {
        if !quiet_toast {
            controller::toast(ui, "Download already in progress…");
        }
        return;
    }
    push_all_lists(ui);
    let short: String = item.title.chars().take(36).collect();
    if !quiet_toast {
        controller::toast(ui, &format!("Downloading offline: {short}…"));
    }
    controller::work_notif(&format!("tube-dl-{}", item.vid), "tube", "Offline Download", &format!("{short}…"), Some(-1.0));

    let w = ui.as_weak();
    crate::bg(move || {
        ensure_thumb_sync(&item.vid);
        let dst = offline_path(&item.vid);
        let result = yt_resolve_audio(&item.vid).and_then(|aud| {
            let direct_res = if let Some(durl) = aud.direct_url {
                download_direct_m4a(&item.vid, &item.title, &durl, &aud.direct_ua, aud.direct_len, &dst)
            } else {
                Err("No direct stream available".into())
            };
            match direct_res {
                Ok(sz) => Ok(sz),
                Err(err) => {
                    eprintln!("tube: direct download {} failed ({err}), trying HLS fallback", item.vid);
                    if let Some(hurl) = aud.hls_url {
                        download_hls_m4a(&hurl, &aud.direct_ua, &dst)
                    } else {
                        Err(err)
                    }
                }
            }
        });
        if let Err(ref e) = result {
            eprintln!("tube: offline download failed for {}: {e}", item.vid);
        }

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.downloading.remove(&item.vid);
                if let Ok(sz) = result {
                    s.db.offline.retain(|o| o.vid != item.vid);
                    s.db.offline.insert(
                        0,
                        OfflineItem {
                            vid: item.vid.clone(),
                            title: item.title.clone(),
                            channel: item.channel.clone(),
                            dur: item.dur.clone(),
                            size_bytes: sz,
                        },
                    );
                    save_db(&s.db);
                }
            });
            match result {
                Ok(sz) => {
                    controller::work_notif(
                        &format!("tube-dl-{}", item.vid),
                        "tube",
                        "Saved Offline",
                        &format!("{} ({})", short, fmt_size(sz)),
                        None,
                    );
                    if !quiet_toast {
                        controller::toast(&ui, &format!("Saved offline: {short}"));
                    }
                    if ui.global::<TubeG>().get_cur_vid().as_str() == item.vid.as_str() {
                        ui.global::<TubeG>().set_cur_offline(true);
                    }
                    crate::ctl_audio::scan_music(&ui);
                }
                Err(e) => {
                    let msg: String = e.chars().take(55).collect();
                    controller::work_notif(&format!("tube-dl-{}", item.vid), "tube", "Download Failed", &msg, None);
                    if !quiet_toast {
                        controller::toast(&ui, &format!("Download failed: {msg}"));
                    }
                }
            }
            push_all_lists(&ui);
        });
    });
}

#[cfg(not(feature = "native"))]
fn start_download_item(_ui: &AppWindow, _item: TrackItem, _quiet_toast: bool) {}

// ---------------------------------------------------------------- Search

fn run_search(ui: &AppWindow, query: String) {
    let gen = STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.feed_gen += 1;
        s.feed_gen
    });
    let g = ui.global::<TubeG>();
    g.set_loading(true);
    g.set_error("".into());

    #[cfg(feature = "native")]
    {
        let w = ui.as_weak();
        crate::bg(move || {
            let res = yt_search(&query);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = w.upgrade() else { return };
                if STATE.with(|s| s.borrow().feed_gen) != gen {
                    return;
                }
                let g = ui.global::<TubeG>();
                g.set_loading(false);
                match res {
                    Ok(list) => {
                        let vids: Vec<String> = list.iter().map(|x| x.vid.clone()).collect();
                        STATE.with(|s| s.borrow_mut().feed = list);
                        g.set_error("".into());
                        push_all_lists(&ui);
                        fetch_thumbs(&ui, vids);
                    }
                    Err(e) => {
                        g.set_error(format!("Offline / failed to load YouTube: {}", e.chars().take(65).collect::<String>()).into());
                    }
                }
            });
        });
    }
}

// ---------------------------------------------------------------- Public wire & timer

pub fn wire(ui: &AppWindow, _st: &Shared) {
    push_all_lists(ui);
    let g = ui.global::<TubeG>();

    g.on_init_tab({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            push_all_lists(&ui);
            let has_offline = STATE.with(|s| !s.borrow().db.offline.is_empty());
            let has_feed = STATE.with(|s| !s.borrow().feed.is_empty());
            let g = ui.global::<TubeG>();
            if !crate::system::wifi_connected() && has_offline {
                g.set_tab(1); // Auto-open Offline tab when no Wi-Fi!
            } else if !has_feed && !g.get_loading() {
                let i = (g.get_cat() as usize).min(CATS.len() - 1);
                run_search(&ui, CATS[i].1.to_string());
            }
        }
    });

    g.on_load_cat({
        let w = ui.as_weak();
        move |idx| {
            let Some(ui) = w.upgrade() else { return };
            let i = (idx as usize).min(CATS.len() - 1);
            let g = ui.global::<TubeG>();
            g.set_cat(i as i32);
            g.set_query("".into());
            run_search(&ui, CATS[i].1.to_string());
        }
    });

    g.on_search({
        let w = ui.as_weak();
        move |raw| {
            let Some(ui) = w.upgrade() else { return };
            let q = raw.trim().to_string();
            if q.is_empty() {
                return;
            }
            let g = ui.global::<TubeG>();
            g.set_tab(0);
            g.set_query(q.clone().into());
            run_search(&ui, q);
        }
    });

    g.on_play_item({
        let w = ui.as_weak();
        move |src, idx| {
            let Some(ui) = w.upgrade() else { return };
            let open_col = ui.global::<TubeG>().get_open_col_id().to_string();
            let list: Vec<TrackItem> = STATE.with(|s| {
                let s = s.borrow();
                match src.as_str() {
                    "feed" => s.feed.clone(),
                    "offline" => s
                        .db
                        .offline
                        .iter()
                        .map(|o| TrackItem {
                            vid: o.vid.clone(),
                            title: o.title.clone(),
                            channel: o.channel.clone(),
                            dur: o.dur.clone(),
                        })
                        .collect(),
                    "col" => s
                        .db
                        .collections
                        .iter()
                        .find(|c| c.id == open_col)
                        .map(|c| c.items.clone())
                        .unwrap_or_default(),
                    "history" => s.db.history.clone(),
                    _ => Vec::new(),
                }
            });
            if (idx as usize) < list.len() {
                play_track_at(&ui, list, idx as usize);
            }
        }
    });

    g.on_play_all_offline({
        let w = ui.as_weak();
        move |shuffle| {
            let Some(ui) = w.upgrade() else { return };
            let mut list: Vec<TrackItem> = STATE.with(|s| {
                s.borrow()
                    .db
                    .offline
                    .iter()
                    .map(|o| TrackItem {
                        vid: o.vid.clone(),
                        title: o.title.clone(),
                        channel: o.channel.clone(),
                        dur: o.dur.clone(),
                    })
                    .collect()
            });
            if list.is_empty() {
                controller::toast(&ui, "No offline audio yet");
                return;
            }
            if shuffle {
                crate::games::Rng::new().shuffle(&mut list);
            }
            play_track_at(&ui, list, 0);
        }
    });

    g.on_play_collection({
        let w = ui.as_weak();
        move |cid, shuffle| {
            let Some(ui) = w.upgrade() else { return };
            let mut list: Vec<TrackItem> = STATE.with(|s| {
                s.borrow()
                    .db
                    .collections
                    .iter()
                    .find(|c| c.id == cid.as_str())
                    .map(|c| c.items.clone())
                    .unwrap_or_default()
            });
            if list.is_empty() {
                controller::toast(&ui, "Collection is empty");
                return;
            }
            if shuffle {
                crate::games::Rng::new().shuffle(&mut list);
            }
            play_track_at(&ui, list, 0);
        }
    });

    g.on_download_item({
        let w = ui.as_weak();
        move |vid, title, channel, dur| {
            let Some(ui) = w.upgrade() else { return };
            start_download_item(
                &ui,
                TrackItem {
                    vid: vid.into(),
                    title: title.into(),
                    channel: channel.into(),
                    dur: dur.into(),
                },
                false,
            );
        }
    });

    g.on_delete_offline({
        let w = ui.as_weak();
        move |vid| {
            let Some(ui) = w.upgrade() else { return };
            let vid = vid.to_string();
            let _ = fs::remove_file(offline_path(&vid));
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.db.offline.retain(|o| o.vid != vid);
                save_db(&s.db);
            });
            if ui.global::<TubeG>().get_cur_vid().as_str() == vid.as_str() {
                ui.global::<TubeG>().set_cur_offline(false);
            }
            push_all_lists(&ui);
            controller::toast(&ui, "Offline audio deleted");
        }
    });

    g.on_download_collection({
        let w = ui.as_weak();
        move |cid| {
            let Some(ui) = w.upgrade() else { return };
            let items: Vec<TrackItem> = STATE.with(|s| {
                s.borrow()
                    .db
                    .collections
                    .iter()
                    .find(|c| c.id == cid.as_str())
                    .map(|c| c.items.iter().filter(|x| !is_offline(&x.vid)).cloned().collect())
                    .unwrap_or_default()
            });
            if items.is_empty() {
                controller::toast(&ui, "All tracks in this collection are already offline");
                return;
            }
            let n = items.len();
            controller::toast(&ui, &format!("Downloading {n} track(s) for offline playback…"));
            for it in items.into_iter().take(20) {
                start_download_item(&ui, it, true);
            }
        }
    });

    g.on_open_col({
        let w = ui.as_weak();
        move |cid| {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<TubeG>().set_open_col_id(cid);
            push_all_lists(&ui);
        }
    });

    g.on_close_col({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<TubeG>().set_open_col_id("".into());
            push_all_lists(&ui);
        }
    });

    g.on_create_col({
        let w = ui.as_weak();
        move |raw| {
            let Some(ui) = w.upgrade() else { return };
            let name = raw.trim().to_string();
            if name.is_empty() {
                return;
            }
            let id = format!(
                "c{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(1)
            );
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                let mut items = Vec::new();
                if ui.global::<TubeG>().get_pick_open() {
                    if let Some(it) = s.pick_item.clone() {
                        items.push(it);
                    }
                }
                s.db.collections.push(Collection { id, name: name.clone(), items });
                save_db(&s.db);
            });
            push_all_lists(&ui);
            controller::toast(&ui, &format!("Collection \"{name}\" created"));
        }
    });

    g.on_delete_col({
        let w = ui.as_weak();
        move |cid| {
            let Some(ui) = w.upgrade() else { return };
            if cid.as_str() == "fav" {
                controller::toast(&ui, "Favorites collection cannot be deleted");
                return;
            }
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.db.collections.retain(|c| c.id != cid.as_str());
                save_db(&s.db);
            });
            let g = ui.global::<TubeG>();
            if g.get_open_col_id() == cid {
                g.set_open_col_id("".into());
            }
            push_all_lists(&ui);
            controller::toast(&ui, "Collection deleted");
        }
    });

    g.on_open_picker({
        let w = ui.as_weak();
        move |vid, title, channel, dur| {
            let Some(ui) = w.upgrade() else { return };
            if vid.is_empty() {
                return;
            }
            STATE.with(|s| {
                s.borrow_mut().pick_item = Some(TrackItem {
                    vid: vid.clone().into(),
                    title: title.clone().into(),
                    channel: channel.into(),
                    dur: dur.into(),
                });
            });
            let g = ui.global::<TubeG>();
            g.set_pick_vid(vid);
            g.set_pick_title(title);
            g.set_pick_open(true);
            push_all_lists(&ui);
        }
    });

    g.on_toggle_in_col({
        let w = ui.as_weak();
        move |cid| {
            let Some(ui) = w.upgrade() else { return };
            let msg = STATE.with(|s| {
                let mut s = s.borrow_mut();
                let Some(item) = s.pick_item.clone() else { return None };
                let Some(col) = s.db.collections.iter_mut().find(|c| c.id == cid.as_str()) else { return None };
                let cname = col.name.clone();
                let added = if let Some(pos) = col.items.iter().position(|x| x.vid == item.vid) {
                    col.items.remove(pos);
                    false
                } else {
                    col.items.insert(0, item);
                    true
                };
                save_db(&s.db);
                Some(if added {
                    format!("Added to {cname}")
                } else {
                    format!("Removed from {cname}")
                })
            });
            push_all_lists(&ui);
            if let Some(m) = msg {
                controller::toast(&ui, &m);
            }
        }
    });

    g.on_remove_from_col({
        let w = ui.as_weak();
        move |cid, vid| {
            let Some(ui) = w.upgrade() else { return };
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                if let Some(col) = s.db.collections.iter_mut().find(|c| c.id == cid.as_str()) {
                    col.items.retain(|x| x.vid != vid.as_str());
                }
                save_db(&s.db);
            });
            push_all_lists(&ui);
            controller::toast(&ui, "Removed from collection");
        }
    });

    g.on_cycle_speed({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let (rate, label) = STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.sp_idx = (s.sp_idx + 1) % SPEEDS.len();
                SPEEDS[s.sp_idx]
            });
            crate::ctl_audio::set_rate(rate);
            ui.global::<TubeG>().set_speed(label.into());
        }
    });

    g.on_skip(|delta| {
        crate::ctl_audio::skip_secs(delta as i64);
    });

    g.on_clear_history({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.db.history.clear();
                save_db(&s.db);
            });
            push_all_lists(&ui);
            controller::toast(&ui, "History cleared");
        }
    });
}

pub fn timer(_ui: &AppWindow, _st: &Shared) -> slint::Timer {
    slint::Timer::default()
}
