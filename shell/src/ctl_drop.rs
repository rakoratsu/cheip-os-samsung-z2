//! Wi-Fi File Drop: lightweight zero-dependency HTTP file server on port 8080
//! allowing fast wireless browse, download, and drag-and-drop upload from any
//! phone or PC browser on the same Wi-Fi network.

use crate::controller::{shared, ui_handle, Shared};
use crate::{AppWindow, Files};
use slint::ComponentHandle;

#[cfg(feature = "native")]
mod native_impl {
    use super::*;
    use crate::files;
    use std::fs::{self, File};
    use std::io::{self, BufWriter, Read, Write};
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::path::{Component, Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    static RUNNING: AtomicBool = AtomicBool::new(false);

    fn detect_local_ip() -> String {
        // 1. Prefer Wi-Fi interface (wlan0) IPv4
        if let Ok(out) = Command::new("ip")
            .args(["-4", "-o", "addr", "show", "dev", "wlan0"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                for tok in s.split_whitespace() {
                    if let Some(ip) = tok.split('/').next() {
                        if ip.chars().filter(|&c| c == '.').count() == 3 && !ip.starts_with("127.") {
                            return ip.to_string();
                        }
                    }
                }
            }
        }
        // 2. Fallback: outbound route local IP (works on Wi-Fi or USB net)
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect("1.1.1.1:80").is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    let ip = addr.ip().to_string();
                    if !ip.starts_with("127.") && !ip.starts_with("0.") {
                        return ip;
                    }
                }
            }
        }
        // 3. Fallback: USB gadget IP
        "172.16.42.1".to_string()
    }

    fn url_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'%' if i + 2 < bytes.len() => {
                    if let (Some(h), Some(l)) = (
                        (bytes[i + 1] as char).to_digit(16),
                        (bytes[i + 2] as char).to_digit(16),
                    ) {
                        out.push(((h << 4) | l) as u8);
                        i += 3;
                        continue;
                    }
                    out.push(bytes[i]);
                    i += 1;
                }
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn url_encode(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 8);
        for &b in s.as_bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                    out.push(b as char);
                }
                _ => {
                    out.push_str(&format!("%{:02X}", b));
                }
            }
        }
        out
    }

    fn html_escape(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&#39;"),
                _ => out.push(c),
            }
        }
        out
    }

    fn parse_query(q: &str) -> Vec<(String, String)> {
        q.split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let mut it = p.splitn(2, '=');
                let k = url_decode(it.next().unwrap_or(""));
                let v = url_decode(it.next().unwrap_or(""));
                (k, v)
            })
            .collect()
    }

    fn qget<'a>(params: &'a [(String, String)], key: &str) -> &'a str {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }

    /// Resolve a user-supplied relative path safely inside `root` (blocks traversal and dotfiles).
    fn resolve_safe(root: &Path, rel: &str) -> Option<(PathBuf, String)> {
        let root_c = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut cur = root_c.clone();
        let mut parts: Vec<String> = Vec::new();
        for comp in Path::new(rel.trim_start_matches('/')).components() {
            match comp {
                Component::Normal(os) => {
                    let s = os.to_string_lossy();
                    if s.is_empty() || s.starts_with('.') || s.contains('\0') {
                        return None;
                    }
                    cur.push(os);
                    parts.push(s.into_owned());
                }
                Component::CurDir => {}
                _ => return None,
            }
        }
        if cur.exists() {
            let c = fs::canonicalize(&cur).ok()?;
            if !c.starts_with(&root_c) {
                return None;
            }
            cur = c;
        } else if let Some(parent) = cur.parent() {
            let pc = fs::canonicalize(parent).ok()?;
            if !pc.starts_with(&root_c) {
                return None;
            }
        }
        Some((cur, parts.join("/")))
    }

    fn sanitize_filename(name: &str) -> Option<String> {
        let base = Path::new(name)
            .file_name()?
            .to_string_lossy()
            .trim()
            .to_string();
        if base.is_empty()
            || base.starts_with('.')
            || base == ".."
            || base.contains('/')
            || base.contains('\\')
            || base.contains('\0')
        {
            return None;
        }
        Some(base)
    }

    fn mime_for(p: &Path) -> &'static str {
        match p
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("png") => "image/png",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            Some("svg") => "image/svg+xml",
            Some("mp4" | "m4v") => "video/mp4",
            Some("webm") => "video/webm",
            Some("mp3") => "audio/mpeg",
            Some("m4a" | "aac") => "audio/mp4",
            Some("ogg" | "opus") => "audio/ogg",
            Some("wav") => "audio/wav",
            Some("flac") => "audio/flac",
            Some("pdf") => "application/pdf",
            Some("txt" | "log" | "md" | "csv" | "json") => "text/plain; charset=utf-8",
            Some("html" | "htm") => "text/html; charset=utf-8",
            Some("zip") => "application/zip",
            _ => "application/octet-stream",
        }
    }

    fn send_resp(stream: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) {
        let hdr = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(hdr.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    fn notify_files_changed() {
        let _ = slint::invoke_from_event_loop(|| {
            if let (Some(ui), Some(st)) = (ui_handle(), shared()) {
                crate::ctl_files::index(&ui, &st, true);
            }
        });
    }

    fn render_index(root: &Path, dir_path: &Path, rel: &str) -> String {
        let storage_info = files::disk_usage(root)
            .map(|(used, total)| {
                format!(
                    "{} bebas dari {}",
                    files::human_size(total.saturating_sub(used)),
                    files::human_size(total)
                )
            })
            .unwrap_or_default();

        let mut dirs: Vec<(String, String)> = Vec::new();
        let mut regs: Vec<(String, String, u64)> = Vec::new();
        if let Ok(rd) = fs::read_dir(dir_path) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let child_rel = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                if let Ok(md) = ent.metadata() {
                    if md.is_dir() {
                        dirs.push((name, child_rel));
                    } else if md.is_file() {
                        regs.push((name, child_rel, md.len()));
                    }
                }
            }
        }
        dirs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        regs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));

        let mut rows = String::new();
        if !rel.is_empty() {
            let parent = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            rows.push_str(&format!(
                "<a class='row dir' href='/?dir={}'><span class='ic'>↩️</span><span class='nm'>.. (Kembali)</span><span class='sz'>Folder</span></a>",
                url_encode(parent)
            ));
        }
        for (name, crel) in &dirs {
            rows.push_str(&format!(
                "<div class='row dir'><a class='main' href='/?dir={}'><span class='ic'>📁</span><span class='nm'>{}</span><span class='sz'>Folder</span></a></div>",
                url_encode(crel),
                html_escape(name)
            ));
        }
        for (name, crel, sz) in &regs {
            let ext = Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let ic = match ext.as_str() {
                "jpg" | "jpeg" | "png" | "webp" | "gif" => "🖼️",
                "mp4" | "mkv" | "webm" | "mov" => "🎬",
                "mp3" | "m4a" | "ogg" | "opus" | "wav" | "flac" => "🎵",
                "pdf" | "txt" | "md" | "doc" | "docx" => "📄",
                "zip" | "tar" | "gz" | "apk" => "📦",
                _ => "📎",
            };
            let enc = url_encode(crel);
            let esc = html_escape(name);
            rows.push_str(&format!(
                "<div class='row'><a class='main' href='/dl?path={enc}' target='_blank'><span class='ic'>{ic}</span><span class='nm'>{esc}</span><span class='sz'>{}</span></a><a class='act' href='/dl?path={enc}&dl=1' title='Unduh'>⬇</a><button class='act del' onclick=\"delFile('{enc}','{}')\" title='Hapus'>🗑</button></div>",
                files::human_size(*sz),
                esc.replace('\'', "")
            ));
        }
        if dirs.is_empty() && regs.is_empty() {
            rows.push_str("<div class='empty'>Folder ini masih kosong. Tarik atau pilih file di atas untuk mengunggah!</div>");
        }

        let cur_label = if rel.is_empty() {
            "Home".to_string()
        } else {
            format!("Home / {}", rel.replace('/', " / "))
        };
        let cur_dir_enc = url_encode(rel);

        format!(
            r#"<!doctype html>
<html lang="id"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Cheip Drop · Samsung Z2</title>
<style>
:root{{--bg:#0e1116;--card:#171c24;--line:#273040;--txt:#f2f5fa;--mut:#9aa5b6;--acc:#3b82f6;--ok:#22c55e;--err:#ef4444}}
*{{box-sizing:border-box}}body{{margin:0;font-family:system-ui,-apple-system,sans-serif;background:var(--bg);color:var(--txt);padding:16px}}
.wrap{{max-width:760px;margin:0 auto}}
.hdr{{display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap;margin-bottom:14px}}
.hdr h1{{margin:0;font-size:20px;display:flex;align-items:center;gap:8px}}
.stor{{font-size:12.5px;color:var(--mut);background:var(--card);padding:6px 12px;border-radius:99px;border:1px solid var(--line)}}
.chips{{display:flex;gap:6px;flex-wrap:wrap;margin-bottom:14px}}
.chip{{text-decoration:none;color:var(--txt);background:var(--card);border:1px solid var(--line);padding:6px 11px;border-radius:99px;font-size:12.5px}}
.chip:hover{{border-color:var(--acc)}}
.drop{{background:var(--card);border:2px dashed #3a4a66;border-radius:16px;padding:18px;text-align:center;margin-bottom:14px;transition:.15s}}
.drop.over{{border-color:var(--acc);background:#1b263b}}
.btn{{background:var(--acc);color:#fff;border:0;padding:9px 16px;border-radius:10px;font-weight:600;font-size:13.5px;cursor:pointer}}
.btn2{{background:#253044;color:var(--txt);border:1px solid var(--line);padding:7px 12px;border-radius:10px;font-size:12.5px;cursor:pointer}}
.pathbar{{display:flex;justify-content:space-between;align-items:center;gap:8px;margin-bottom:10px;font-size:13px;color:var(--mut)}}
.list{{background:var(--card);border:1px solid var(--line);border-radius:16px;overflow:hidden}}
.row{{display:flex;align-items:center;gap:8px;padding:10px 12px;border-bottom:1px solid var(--line);text-decoration:none;color:var(--txt)}}
.row:last-child{{border-bottom:0}}.row:hover{{background:#1e2532}}
.row .main{{display:flex;align-items:center;gap:10px;flex:1;min-width:0;text-decoration:none;color:var(--txt)}}
.ic{{font-size:18px;flex-shrink:0}}.nm{{flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-size:14px}}
.sz{{font-size:12px;color:var(--mut);flex-shrink:0}}
.act{{background:#232c3d;color:var(--txt);border:0;border-radius:8px;width:32px;height:32px;display:inline-flex;align-items:center;justify-content:center;text-decoration:none;cursor:pointer;font-size:14px;flex-shrink:0}}
.act.del:hover{{background:var(--err)}}
.empty{{padding:28px;text-align:center;color:var(--mut);font-size:13.5px}}
#prog{{margin-top:10px;font-size:12.5px;color:#93c5fd;min-height:18px}}
</style></head><body><div class="wrap">
<div class="hdr"><h1>📡 Cheip Wi-Fi Drop</h1><span class="stor">{}</span></div>
<div class="chips">
  <a class="chip" href="/?dir=">🏠 Home</a>
  <a class="chip" href="/?dir=Pictures/Camera">📷 Kamera</a>
  <a class="chip" href="/?dir=Pictures">🖼️ Foto</a>
  <a class="chip" href="/?dir=Videos">🎬 Video</a>
  <a class="chip" href="/?dir=Music">🎵 Musik</a>
  <a class="chip" href="/?dir=Downloads">📥 Unduhan</a>
  <a class="chip" href="/?dir=Documents">📄 Dokumen</a>
</div>
<div class="drop" id="dz">
  <input type="file" id="fi" multiple style="display:none">
  <button class="btn" onclick="document.getElementById('fi').click()">⬆ Pilih File untuk Kirim ke Z2</button>
  <div style="margin-top:8px;font-size:12px;color:var(--mut)">atau tarik &amp; lepas file ke kotak ini (tujuan: <b>{}</b>)</div>
  <div id="prog"></div>
</div>
<div class="pathbar"><span>📂 {}</span><button class="btn2" onclick="mkDir()">+ Folder Baru</button></div>
<div class="list">{rows}</div>
</div>
<script>
const curDir = "{cur_dir_enc}";
const prog = document.getElementById('prog');
async function uploadFiles(files) {{
  if (!files || !files.length) return;
  let ok = 0;
  for (let i = 0; i < files.length; i++) {{
    const f = files[i];
    prog.textContent = 'Mengunggah (' + (i+1) + '/' + files.length + '): ' + f.name + '…';
    const r = await fetch('/upload?dir=' + curDir + '&name=' + encodeURIComponent(f.name), {{
      method: 'POST', body: f
    }});
    if (r.ok) ok++; else prog.textContent = 'Gagal unggah ' + f.name;
  }}
  prog.textContent = 'Selesai! ' + ok + ' file terkirim.';
  setTimeout(() => location.reload(), 400);
}}
document.getElementById('fi').addEventListener('change', e => uploadFiles(e.target.files));
const dz = document.getElementById('dz');
dz.addEventListener('dragover', e => {{ e.preventDefault(); dz.classList.add('over'); }});
dz.addEventListener('dragleave', () => dz.classList.remove('over'));
dz.addEventListener('drop', e => {{ e.preventDefault(); dz.classList.remove('over'); uploadFiles(e.dataTransfer.files); }});
async function mkDir() {{
  const n = prompt('Nama folder baru:');
  if (!n) return;
  const r = await fetch('/mkdir?dir=' + curDir + '&name=' + encodeURIComponent(n), {{ method: 'POST' }});
  if (r.ok) location.reload(); else alert('Gagal membuat folder');
}}
async function delFile(p, n) {{
  if (!confirm('Hapus ' + n + ' dari Samsung Z2?')) return;
  const r = await fetch('/delete?path=' + p, {{ method: 'POST' }});
  if (r.ok) location.reload(); else alert('File dilindungi atau gagal dihapus');
}}
</script></body></html>"#,
            html_escape(&storage_info),
            html_escape(&cur_label),
            html_escape(&cur_label)
        )
    }

    fn handle_client(mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));

        // Read HTTP headers (up to 16 KB)
        let mut hdr_buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 2048];
        let mut hdr_end = None;
        while hdr_buf.len() < 16384 {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    hdr_buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        hdr_end = Some(pos + 4);
                        break;
                    }
                }
                Err(_) => return,
            }
        }
        let Some(hend) = hdr_end else { return };
        let hdr_str = String::from_utf8_lossy(&hdr_buf[..hend]);
        let mut lines = hdr_str.lines();
        let req_line = lines.next().unwrap_or("");
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");

        let mut content_len: u64 = 0;
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }

        let (route, query) = target.split_once('?').unwrap_or((target, ""));
        let params = parse_query(query);
        let root = files::home();
        let leftover = &hdr_buf[hend..];

        match (method, route) {
            ("GET", "/" | "/index.html") => {
                let dir_rel = qget(&params, "dir");
                let Some((path, clean_rel)) = resolve_safe(&root, dir_rel) else {
                    send_resp(&mut stream, "400 Bad Request", "text/plain", b"Invalid path");
                    return;
                };
                if !path.is_dir() {
                    send_resp(&mut stream, "404 Not Found", "text/plain", b"Folder not found");
                    return;
                }
                let html = render_index(&root, &path, &clean_rel);
                send_resp(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    html.as_bytes(),
                );
            }
            ("GET", "/dl") => {
                let rel = qget(&params, "path");
                let force_dl = qget(&params, "dl") == "1";
                let Some((path, _)) = resolve_safe(&root, rel) else {
                    send_resp(&mut stream, "400 Bad Request", "text/plain", b"Invalid path");
                    return;
                };
                let Ok(mut f) = File::open(&path) else {
                    send_resp(&mut stream, "404 Not Found", "text/plain", b"Not found");
                    return;
                };
                let Ok(md) = f.metadata() else {
                    send_resp(&mut stream, "404 Not Found", "text/plain", b"Not found");
                    return;
                };
                if !md.is_file() {
                    send_resp(&mut stream, "400 Bad Request", "text/plain", b"Not a file");
                    return;
                }
                let fname = path
                    .file_name()
                    .map(|n| n.to_string_lossy().replace('"', "_"))
                    .unwrap_or_else(|| "file".into());
                let disp = if force_dl {
                    format!("Content-Disposition: attachment; filename=\"{fname}\"\r\n")
                } else {
                    String::new()
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
                    mime_for(&path),
                    md.len(),
                    disp
                );
                if stream.write_all(hdr.as_bytes()).is_err() {
                    return;
                }
                let mut buf = [0u8; 32768];
                loop {
                    match f.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = stream.flush();
            }
            ("POST", "/upload") => {
                let dir_rel = qget(&params, "dir");
                let raw_name = qget(&params, "name");
                let Some((dir_path, _)) = resolve_safe(&root, dir_rel) else {
                    send_resp(&mut stream, "400 Bad Request", "text/plain", b"Bad dir");
                    return;
                };
                let Some(fname) = sanitize_filename(raw_name) else {
                    send_resp(&mut stream, "400 Bad Request", "text/plain", b"Bad filename");
                    return;
                };
                if !dir_path.is_dir() {
                    let _ = fs::create_dir_all(&dir_path);
                }
                let dst = dir_path.join(&fname);
                let Ok(file) = File::create(&dst) else {
                    send_resp(&mut stream, "500 Internal Server Error", "text/plain", b"Create failed");
                    return;
                };
                let mut w = BufWriter::with_capacity(32768, file);
                let mut rem = content_len;
                let init_take = (leftover.len() as u64).min(rem) as usize;
                if init_take > 0 {
                    if w.write_all(&leftover[..init_take]).is_err() {
                        send_resp(&mut stream, "500 Internal Server Error", "text/plain", b"Write failed");
                        return;
                    }
                    rem -= init_take as u64;
                }
                let mut buf = [0u8; 32768];
                while rem > 0 {
                    let want = (buf.len() as u64).min(rem) as usize;
                    match stream.read(&mut buf[..want]) {
                        Ok(0) => break,
                        Ok(n) => {
                            if w.write_all(&buf[..n]).is_err() {
                                send_resp(&mut stream, "500 Internal Server Error", "text/plain", b"Write failed");
                                return;
                            }
                            rem -= n as u64;
                        }
                        Err(_) => break,
                    }
                }
                let _ = w.flush();
                notify_files_changed();
                send_resp(&mut stream, "200 OK", "text/plain", b"OK");
            }
            ("POST", "/mkdir") => {
                let dir_rel = qget(&params, "dir");
                let raw_name = qget(&params, "name");
                let (Some((dir_path, _)), Some(fname)) =
                    (resolve_safe(&root, dir_rel), sanitize_filename(raw_name))
                else {
                    send_resp(&mut stream, "400 Bad Request", "text/plain", b"Invalid name");
                    return;
                };
                if fs::create_dir_all(dir_path.join(fname)).is_ok() {
                    notify_files_changed();
                    send_resp(&mut stream, "200 OK", "text/plain", b"OK");
                } else {
                    send_resp(&mut stream, "500 Internal Server Error", "text/plain", b"Failed");
                }
            }
            ("POST", "/delete") => {
                let rel = qget(&params, "path");
                let Some((path, _)) = resolve_safe(&root, rel) else {
                    send_resp(&mut stream, "400 Bad Request", "text/plain", b"Invalid path");
                    return;
                };
                if files::protected(&path) || !path.is_file() {
                    send_resp(&mut stream, "403 Forbidden", "text/plain", b"Protected");
                    return;
                }
                if fs::remove_file(&path).is_ok() {
                    notify_files_changed();
                    send_resp(&mut stream, "200 OK", "text/plain", b"OK");
                } else {
                    send_resp(&mut stream, "500 Internal Server Error", "text/plain", b"Delete failed");
                }
            }
            _ => {
                send_resp(&mut stream, "404 Not Found", "text/plain", b"Not found");
            }
        }
    }

    fn start_server(ui: &AppWindow) {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }
        let listener = TcpListener::bind("0.0.0.0:8080")
            .or_else(|_| TcpListener::bind("0.0.0.0:8088"));
        let Ok(listener) = listener else {
            RUNNING.store(false, Ordering::SeqCst);
            let f = ui.global::<Files>();
            f.set_drop_on(false);
            f.set_drop_note("Port 8080 sedang dipakai".into());
            return;
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(8080);
        let _ = listener.set_nonblocking(true);
        let ip = detect_local_ip();
        let url = format!("http://{ip}:{port}");
        let f = ui.global::<Files>();
        f.set_drop_on(true);
        f.set_drop_url(url.clone().into());
        f.set_drop_note("Buka alamat ini di browser HP/PC (Wi-Fi sama)".into());
        eprintln!("drop: Wi-Fi File Drop started on {url}");

        std::thread::spawn(move || {
            while RUNNING.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        std::thread::spawn(move || handle_client(stream));
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(120));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            eprintln!("drop: Wi-Fi File Drop stopped");
        });
    }

    fn stop_server(ui: &AppWindow) {
        RUNNING.store(false, Ordering::SeqCst);
        let f = ui.global::<Files>();
        f.set_drop_on(false);
        f.set_drop_url("".into());
        f.set_drop_note("".into());
    }

    pub fn wire(ui: &AppWindow, st: &Shared) {
        let live = st.borrow().live;
        let weak = ui.as_weak();
        ui.global::<Files>().on_drop_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !live {
                let f = ui.global::<Files>();
                let next = !f.get_drop_on();
                f.set_drop_on(next);
                f.set_drop_url(if next { "http://192.168.1.22:8080".into() } else { "".into() });
                return;
            }
            if RUNNING.load(Ordering::Relaxed) {
                stop_server(&ui);
            } else {
                start_server(&ui);
            }
        });
    }
}

#[cfg(feature = "native")]
pub use native_impl::wire;

#[cfg(not(feature = "native"))]
pub fn wire(ui: &AppWindow, _st: &Shared) {
    let weak = ui.as_weak();
    ui.global::<Files>().on_drop_toggle(move || {
        if let Some(ui) = weak.upgrade() {
            let f = ui.global::<Files>();
            let next = !f.get_drop_on();
            f.set_drop_on(next);
            f.set_drop_url(if next { "http://192.168.1.22:8080".into() } else { "".into() });
        }
    });
}
