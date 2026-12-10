//! Native WhatsApp (whatsmeow on 127.0.0.1:8781) & Telegram (gotd/td on 127.0.0.1:8782)
//! controllers for Cheip OS. Zero browser / WebKit overhead: lightweight localhost JSON bridge.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

use crate::controller::{self, Shared};
use crate::{AppWindow, ChatListRow, ChatMsgRow, Shell, TgG, WaG};

const WA_BASE: &str = "http://127.0.0.1:8781";
const TG_BASE: &str = "http://127.0.0.1:8782";

#[derive(Clone, Default, Deserialize)]
struct NotifInfo {
    #[serde(default)]
    id: String,
    #[serde(default)]
    chat_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    kind: String,
}

#[derive(Clone, Default, Deserialize)]
struct StatusResp {
    #[serde(default)]
    state: String,
    #[serde(default)]
    self_name: String,
    #[serde(default)]
    self_id: String,
    #[serde(default)]
    pair_code: String,
    #[serde(default)]
    qr_path: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    unread_total: i32,
    #[serde(default)]
    archived_count: i32,
    #[serde(default)]
    rev: u64,
    #[serde(default)]
    latest_notif: Option<NotifInfo>,
}

#[derive(Clone, Default, Deserialize)]
struct ChatJson {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    last: String,
    #[serde(default)]
    when: String,
    #[serde(default)]
    unread: i32,
    #[serde(default)]
    is_group: bool,
    #[serde(default)]
    muted: bool,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    avatar_path: String,
    #[serde(default)]
    typing: String,
}

#[derive(Clone, Default, Deserialize)]
struct MsgJson {
    #[serde(default)]
    id: String,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    sender_jid: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    when: String,
    #[serde(default)]
    out: bool,
    #[serde(default)]
    media_type: String,
    #[serde(default)]
    media_path: String,
    #[serde(default)]
    thumb_path: String,
    #[serde(default)]
    can_download: bool,
    #[serde(default)]
    quote_sender: String,
    #[serde(default)]
    quote_text: String,
    #[serde(default)]
    status: i32,
    #[serde(default)]
    reactions: String,
    #[serde(default)]
    deleted: bool,
}

static WA_REV: AtomicU64 = AtomicU64::new(0);
static TG_REV: AtomicU64 = AtomicU64::new(0);
static WA_POLLING: AtomicBool = AtomicBool::new(false);
static TG_POLLING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static WA_LAST_NOTIF: RefCell<String> = const { RefCell::new(String::new()) };
    static TG_LAST_NOTIF: RefCell<String> = const { RefCell::new(String::new()) };
    static WA_LAST_MSG_ID: RefCell<String> = const { RefCell::new(String::new()) };
    static TG_LAST_MSG_ID: RefCell<String> = const { RefCell::new(String::new()) };
    static WA_CHAT_META: RefCell<HashMap<String, ChatJson>> = RefCell::new(HashMap::new());
    static TG_CHAT_META: RefCell<HashMap<String, ChatJson>> = RefCell::new(HashMap::new());
    static IMG_CACHE: RefCell<HashMap<(String, u32), Image>> = RefCell::new(HashMap::new());
}

fn initial_of(name: &str) -> slint::SharedString {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
        .into()
}

/// RAM-safe image decoder for 1 GiB devices: downscales photos/avatars and caches in memory.
fn load_scaled_image(path: &str, max_side: u32) -> Option<Image> {
    if path.is_empty() {
        return None;
    }
    let key = (path.to_string(), max_side);
    if let Some(im) = IMG_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return Some(im);
    }
    let p = PathBuf::from(path);
    if !p.exists() {
        return None;
    }
    let img = image::ImageReader::open(&p)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let (w, h) = (img.width(), img.height());
    let resized = if w > max_side || h > max_side {
        img.resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    let (rw, rh) = rgba.dimensions();
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rw, rh);
    let slint_img = Image::from_rgba8(buf);
    IMG_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 140 {
            c.clear();
        }
        c.insert(key, slint_img.clone());
    });
    Some(slint_img)
}

fn to_chat_rows(list: &[ChatJson]) -> ModelRc<ChatListRow> {
    let rows: Vec<ChatListRow> = list
        .iter()
        .map(|c| {
            let (avatar, has_avatar) = match load_scaled_image(&c.avatar_path, 96) {
                Some(im) => (im, true),
                None => (Image::default(), false),
            };
            ChatListRow {
                id: c.id.clone().into(),
                name: c.name.clone().into(),
                initial: initial_of(&c.name),
                last: c.last.clone().into(),
                when: c.when.clone().into(),
                unread: c.unread,
                is_group: c.is_group,
                muted: c.muted,
                pinned: c.pinned,
                archived: c.archived,
                typing: c.typing.clone().into(),
                avatar,
                has_avatar,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

fn to_msg_rows(list: &[MsgJson]) -> ModelRc<ChatMsgRow> {
    let rows: Vec<ChatMsgRow> = list
        .iter()
        .map(|m| {
            let is_visual = matches!(m.media_type.as_str(), "image" | "sticker" | "video");
            let preview_src = if !m.media_path.is_empty() && m.media_type != "video" {
                m.media_path.as_str()
            } else if !m.thumb_path.is_empty() {
                m.thumb_path.as_str()
            } else {
                ""
            };
            let (img, has_img) = if is_visual && !preview_src.is_empty() {
                match load_scaled_image(preview_src, 340) {
                    Some(im) => (im, true),
                    None => (Image::default(), false),
                }
            } else {
                (Image::default(), false)
            };
            ChatMsgRow {
                id: m.id.clone().into(),
                sender: m.sender.clone().into(),
                sender_jid: m.sender_jid.clone().into(),
                text: m.text.clone().into(),
                when: m.when.clone().into(),
                out: m.out,
                media_type: m.media_type.clone().into(),
                media_path: m.media_path.clone().into(),
                thumb_path: m.thumb_path.clone().into(),
                can_download: m.can_download,
                img,
                has_img,
                quote_sender: m.quote_sender.clone().into(),
                quote_text: m.quote_text.clone().into(),
                status: m.status,
                reactions: m.reactions.clone().into(),
                deleted: m.deleted,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

#[cfg(feature = "native")]
fn url_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[cfg(feature = "native")]
fn http_get_json<T: for<'de> Deserialize<'de>>(url: &str, timeout_s: u64) -> Result<T, String> {
    let resp = ureq::get(url)
        .timeout(Duration::from_secs(timeout_s))
        .call()
        .map_err(|e| e.to_string())?;
    let txt = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&txt).map_err(|e| e.to_string())
}

#[cfg(feature = "native")]
fn http_post_json(url: &str, body: serde_json::Value, timeout_s: u64) -> Result<serde_json::Value, String> {
    match ureq::post(url)
        .timeout(Duration::from_secs(timeout_s))
        .send_json(body)
    {
        Ok(resp) => {
            let txt = resp.into_string().map_err(|e| e.to_string())?;
            serde_json::from_str(&txt).map_err(|e| e.to_string())
        }
        Err(ureq::Error::Status(_, resp)) => {
            let txt = resp.into_string().unwrap_or_default();
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                if let Some(err) = v.get("error").and_then(|x| x.as_str()) {
                    return Err(err.to_string());
                }
            }
            Err(if txt.is_empty() { "Permintaan gagal".into() } else { txt })
        }
        Err(e) => Err(e.to_string()),
    }
}

fn sync_open_chat_header(ui: &AppWindow) {
    let g = ui.global::<WaG>();
    let open = g.get_open_chat_id().to_string();
    if open.is_empty() {
        return;
    }
    let meta = WA_CHAT_META.with(|m| m.borrow().get(&open).cloned());
    if let Some(c) = meta {
        g.set_open_chat_name(c.name.clone().into());
        g.set_open_chat_initial(initial_of(&c.name));
        g.set_open_chat_group(c.is_group);
        g.set_open_chat_muted(c.muted);
        g.set_open_chat_pinned(c.pinned);
        g.set_open_chat_archived(c.archived);
        g.set_open_chat_typing(c.typing.into());
        if let Some(av) = load_scaled_image(&c.avatar_path, 96) {
            g.set_open_chat_avatar(av);
            g.set_open_chat_has_avatar(true);
        } else {
            g.set_open_chat_has_avatar(false);
        }
    }
}

#[cfg(feature = "native")]
fn poll_wa(ui: &AppWindow, force: bool) {
    if WA_POLLING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let w = ui.as_weak();
    let g = ui.global::<WaG>();
    let query = g.get_query().to_string();
    let tab = g.get_tab().to_string();
    let open_chat = g.get_open_chat_id().to_string();
    crate::bg(move || {
        let status_res = http_get_json::<StatusResp>(&format!("{WA_BASE}/status"), 4);
        let (chats_opt, msgs_opt) = match &status_res {
            Ok(s) => {
                let prev = WA_REV.load(Ordering::Acquire);
                if force || s.rev != prev {
                    WA_REV.store(s.rev, Ordering::Release);
                    let chats = if s.state == "ready" || s.state == "connecting" || !query.is_empty() {
                        let u = if query.is_empty() {
                            format!("{WA_BASE}/chats?tab={}", url_enc(&tab))
                        } else {
                            format!("{WA_BASE}/chats?q={}", url_enc(&query))
                        };
                        http_get_json::<Vec<ChatJson>>(&u, 5).ok()
                    } else {
                        None
                    };
                    let msgs = if !open_chat.is_empty() {
                        http_get_json::<Vec<MsgJson>>(
                            &format!("{WA_BASE}/messages?chat={}&limit=70", url_enc(&open_chat)),
                            5,
                        )
                        .ok()
                    } else {
                        None
                    };
                    (chats, msgs)
                } else {
                    (None, None)
                }
            }
            Err(_) => (None, None),
        };
        WA_POLLING.store(false, Ordering::Release);

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<WaG>();
            match status_res {
                Ok(s) => {
                    g.set_state(s.state.clone().into());
                    g.set_self_name(s.self_name.into());
                    g.set_self_id(s.self_id.into());
                    g.set_pair_code(s.pair_code.into());
                    g.set_error(s.error.into());
                    g.set_unread_total(s.unread_total);
                    g.set_archived_count(s.archived_count);
                    if s.state == "qr" && !s.qr_path.is_empty() {
                        let p = PathBuf::from(&s.qr_path);
                        if p.exists() {
                            if let Ok(im) = Image::load_from_path(&p) {
                                g.set_qr_img(im);
                                g.set_has_qr(true);
                            }
                        }
                    } else if s.state != "qr" {
                        g.set_has_qr(false);
                    }
                    if let Some(ch) = chats_opt {
                        WA_CHAT_META.with(|m| {
                            let mut m = m.borrow_mut();
                            for c in &ch {
                                m.insert(c.id.clone(), c.clone());
                            }
                        });
                        g.set_chats(to_chat_rows(&ch));
                        sync_open_chat_header(&ui);
                    }
                    if let Some(ms) = msgs_opt {
                        if g.get_open_chat_id().as_str() == open_chat.as_str() {
                            let newest_id = ms.last().map(|x| x.id.clone()).unwrap_or_default();
                            let should_scroll = WA_LAST_MSG_ID.with(|last| {
                                let mut last = last.borrow_mut();
                                if *last != newest_id {
                                    *last = newest_id;
                                    true
                                } else {
                                    false
                                }
                            });
                            // Hot-swap full-res image into open photo viewer if download completed
                            if g.get_viewer_open() && g.get_viewer_is_thumb() {
                                let vid = g.get_viewer_msg_id().to_string();
                                if let Some(hit) = ms.iter().find(|x| x.id == vid && !x.media_path.is_empty()) {
                                    if let Some(im) = load_scaled_image(&hit.media_path, 960) {
                                        g.set_viewer_img(im);
                                        g.set_viewer_has_img(true);
                                        g.set_viewer_path(hit.media_path.clone().into());
                                        g.set_viewer_is_thumb(false);
                                        g.set_viewer_loading(false);
                                    }
                                }
                            }
                            g.set_messages(to_msg_rows(&ms));
                            if should_scroll {
                                g.set_scroll_seq(g.get_scroll_seq().wrapping_add(1));
                            }
                        }
                    }
                    if let Some(n) = s.latest_notif {
                        if !n.id.is_empty() {
                            let is_new = WA_LAST_NOTIF.with(|last| {
                                let mut last = last.borrow_mut();
                                if *last != n.id {
                                    let had = !last.is_empty();
                                    *last = n.id.clone();
                                    had
                                } else {
                                    false
                                }
                            });
                            let is_call = n.kind == "call";
                            let viewing = !is_call
                                && ui.global::<Shell>().get_app_open()
                                && ui.global::<Shell>().get_app_id() == "wa"
                                && g.get_open_chat_id().as_str() == n.chat_id.as_str();
                            if is_new && !viewing {
                                if let Some(st) = controller::shared() {
                                    if let Ok(mut state) = st.try_borrow_mut() {
                                        let title = if is_call {
                                            n.title.clone()
                                        } else {
                                            format!("WhatsApp · {}", n.title)
                                        };
                                        let snd = if is_call {
                                            crate::feedback::Sound::Ring(0)
                                        } else {
                                            crate::feedback::Sound::Message
                                        };
                                        controller::post(&ui, &mut state, "wa", &title, &n.body, snd);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    g.set_state("offline".into());
                    g.set_error("Layanan cheip-wa belum aktif".into());
                }
            }
        });
    });
}

fn sync_open_tg_header(ui: &AppWindow) {
    let g = ui.global::<TgG>();
    let open = g.get_open_chat_id().to_string();
    if open.is_empty() {
        return;
    }
    let meta = TG_CHAT_META.with(|m| m.borrow().get(&open).cloned());
    if let Some(c) = meta {
        g.set_open_chat_name(c.name.clone().into());
        g.set_open_chat_initial(initial_of(&c.name));
        g.set_open_chat_group(c.is_group);
        g.set_open_chat_muted(c.muted);
        g.set_open_chat_pinned(c.pinned);
        g.set_open_chat_archived(c.archived);
        if let Some(av) = load_scaled_image(&c.avatar_path, 96) {
            g.set_open_chat_avatar(av);
            g.set_open_chat_has_avatar(true);
        } else {
            g.set_open_chat_has_avatar(false);
        }
    }
}

#[cfg(feature = "native")]
fn poll_tg(ui: &AppWindow, force: bool) {
    if TG_POLLING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let w = ui.as_weak();
    let g = ui.global::<TgG>();
    let query = g.get_query().to_string();
    let tab = g.get_tab().to_string();
    let open_chat = g.get_open_chat_id().to_string();
    crate::bg(move || {
        let status_res = http_get_json::<StatusResp>(&format!("{TG_BASE}/status"), 4);
        let (chats_opt, msgs_opt) = match &status_res {
            Ok(s) => {
                let prev = TG_REV.load(Ordering::Acquire);
                if force || s.rev != prev {
                    TG_REV.store(s.rev, Ordering::Release);
                    let chats = if s.state == "ready" || s.state == "connecting" || !query.is_empty() {
                        let u = if query.is_empty() {
                            format!("{TG_BASE}/chats?tab={}", url_enc(&tab))
                        } else {
                            format!("{TG_BASE}/chats?q={}", url_enc(&query))
                        };
                        http_get_json::<Vec<ChatJson>>(&u, 6).ok()
                    } else {
                        None
                    };
                    let msgs = if !open_chat.is_empty() && (s.state == "ready" || s.state == "connecting") {
                        http_get_json::<Vec<MsgJson>>(
                            &format!("{TG_BASE}/messages?chat={}&limit=60", url_enc(&open_chat)),
                            12,
                        )
                        .ok()
                    } else {
                        None
                    };
                    (chats, msgs)
                } else {
                    (None, None)
                }
            }
            Err(_) => (None, None),
        };
        TG_POLLING.store(false, Ordering::Release);

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<TgG>();
            match status_res {
                Ok(s) => {
                    g.set_state(s.state.clone().into());
                    g.set_self_name(s.self_name.into());
                    g.set_self_id(s.self_id.into());
                    g.set_error(s.error.into());
                    g.set_unread_total(s.unread_total);
                    g.set_archived_count(s.archived_count);
                    if s.state == "qr" && !s.qr_path.is_empty() {
                        let p = PathBuf::from(&s.qr_path);
                        if p.exists() {
                            if let Ok(im) = Image::load_from_path(&p) {
                                g.set_qr_img(im);
                                g.set_has_qr(true);
                            }
                        }
                    } else if s.state != "qr" {
                        g.set_has_qr(false);
                    }
                    if let Some(ch) = chats_opt {
                        TG_CHAT_META.with(|m| {
                            let mut m = m.borrow_mut();
                            for c in &ch {
                                m.insert(c.id.clone(), c.clone());
                            }
                        });
                        g.set_chats(to_chat_rows(&ch));
                        sync_open_tg_header(&ui);
                    }
                    if let Some(ms) = msgs_opt {
                        if g.get_open_chat_id().as_str() == open_chat.as_str() {
                            let newest_id = ms.last().map(|x| x.id.clone()).unwrap_or_default();
                            let should_scroll = TG_LAST_MSG_ID.with(|last| {
                                let mut last = last.borrow_mut();
                                if *last != newest_id {
                                    *last = newest_id;
                                    true
                                } else {
                                    false
                                }
                            });
                            if g.get_viewer_open() && !g.get_viewer_has_img() {
                                let vid = g.get_viewer_msg_id().to_string();
                                if let Some(hit) = ms.iter().find(|x| x.id == vid && !x.media_path.is_empty()) {
                                    if let Some(im) = load_scaled_image(&hit.media_path, 960) {
                                        g.set_viewer_img(im);
                                        g.set_viewer_has_img(true);
                                        g.set_viewer_path(hit.media_path.clone().into());
                                        g.set_viewer_loading(false);
                                    }
                                }
                            }
                            g.set_messages(to_msg_rows(&ms));
                            if should_scroll {
                                g.set_scroll_seq(g.get_scroll_seq().wrapping_add(1));
                            }
                        }
                    }
                    if let Some(n) = s.latest_notif {
                        if !n.id.is_empty() {
                            let is_new = TG_LAST_NOTIF.with(|last| {
                                let mut last = last.borrow_mut();
                                if *last != n.id {
                                    let had = !last.is_empty();
                                    *last = n.id.clone();
                                    had
                                } else {
                                    false
                                }
                            });
                            let viewing = ui.global::<Shell>().get_app_open()
                                && ui.global::<Shell>().get_app_id() == "tg"
                                && g.get_open_chat_id().as_str() == n.chat_id.as_str();
                            if is_new && !viewing {
                                if let Some(st) = controller::shared() {
                                    if let Ok(mut state) = st.try_borrow_mut() {
                                        controller::post(
                                            &ui,
                                            &mut state,
                                            "tg",
                                            &format!("Telegram · {}", n.title),
                                            &n.body,
                                            crate::feedback::Sound::Message,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    g.set_state("offline".into());
                    g.set_error("Layanan cheip-tg belum aktif".into());
                }
            }
        });
    });
}

#[cfg(not(feature = "native"))]
fn poll_wa(_ui: &AppWindow, _force: bool) {}
#[cfg(not(feature = "native"))]
fn poll_tg(_ui: &AppWindow, _force: bool) {}

pub fn wire(ui: &AppWindow, _st: &Shared) {
    // ---------------- WhatsApp callbacks ----------------
    let wa = ui.global::<WaG>();
    wa.on_refresh({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            #[cfg(feature = "native")]
            crate::bg(|| {
                let _ = http_post_json(&format!("{WA_BASE}/refresh"), json!({}), 8);
            });
            poll_wa(&ui, true);
        }
    });

    wa.on_request_qr({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<WaG>().set_busy(true);
            ui.global::<WaG>().set_error("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{WA_BASE}/auth/qr"), json!({}), 12);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        ui.global::<WaG>().set_busy(false);
                        if let Err(e) = res {
                            ui.global::<WaG>().set_error(e.into());
                        }
                        poll_wa(&ui, true);
                    });
                });
            }
        }
    });

    wa.on_request_pair({
        let w = ui.as_weak();
        move |phone| {
            let Some(ui) = w.upgrade() else { return };
            let phone = phone.trim().to_string();
            if phone.is_empty() {
                controller::toast(&ui, "Masukkan nomor HP WhatsApp dulu");
                return;
            }
            ui.global::<WaG>().set_busy(true);
            ui.global::<WaG>().set_error("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{WA_BASE}/auth/pair"), json!({ "phone": phone }), 25);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        ui.global::<WaG>().set_busy(false);
                        match res {
                            Ok(v) => {
                                if let Some(code) = v.get("code").and_then(|x| x.as_str()) {
                                    ui.global::<WaG>().set_pair_code(code.into());
                                }
                            }
                            Err(e) => {
                                ui.global::<WaG>().set_error(e.into());
                            }
                        }
                        poll_wa(&ui, true);
                    });
                });
            }
        }
    });

    wa.on_logout({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<WaG>().set_busy(true);
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{WA_BASE}/auth/logout"), json!({}), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        let g = ui.global::<WaG>();
                        g.set_busy(false);
                        g.set_open_chat_id("".into());
                        g.set_viewer_open(false);
                        g.set_chats(ModelRc::new(VecModel::from(Vec::<ChatListRow>::new())));
                        g.set_messages(ModelRc::new(VecModel::from(Vec::<ChatMsgRow>::new())));
                        controller::toast(&ui, "WhatsApp keluar");
                        poll_wa(&ui, true);
                    });
                });
            }
        }
    });

    wa.on_search({
        let w = ui.as_weak();
        move |q| {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<WaG>().set_query(q);
            poll_wa(&ui, true);
        }
    });

    wa.on_set_tab({
        let w = ui.as_weak();
        move |tab| {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<WaG>().set_tab(tab);
            poll_wa(&ui, true);
        }
    });

    wa.on_open_chat({
        let w = ui.as_weak();
        move |id, name, is_group| {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<WaG>();
            let cid = id.to_string();
            g.set_open_chat_id(id);
            g.set_open_chat_initial(initial_of(name.as_str()));
            g.set_open_chat_name(name);
            g.set_open_chat_group(is_group);
            g.set_reply_id("".into());
            g.set_reply_sender("".into());
            g.set_reply_sender_jid("".into());
            g.set_reply_text("".into());
            g.set_viewer_open(false);
            g.set_messages(ModelRc::new(VecModel::from(Vec::<ChatMsgRow>::new())));
            WA_LAST_MSG_ID.with(|l| l.borrow_mut().clear());
            sync_open_chat_header(&ui);

            // Auto Mark-as-Read on WhatsApp servers
            #[cfg(feature = "native")]
            {
                let cid2 = cid.clone();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{WA_BASE}/chat/read"), json!({ "chat": cid2 }), 6);
                });
            }
            poll_wa(&ui, true);
        }
    });

    wa.on_close_chat({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<WaG>();
            g.set_viewer_open(false);
            g.set_reply_id("".into());
            g.set_open_chat_id("".into());
            poll_wa(&ui, true);
        }
    });

    wa.on_toggle_mute({
        let w = ui.as_weak();
        move |chat, muted| {
            let Some(ui) = w.upgrade() else { return };
            let cid = chat.to_string();
            if cid.is_empty() {
                return;
            }
            let g = ui.global::<WaG>();
            if g.get_open_chat_id().as_str() == cid.as_str() {
                g.set_open_chat_muted(muted);
            }
            WA_CHAT_META.with(|m| {
                if let Some(c) = m.borrow_mut().get_mut(&cid) {
                    c.muted = muted;
                }
            });
            controller::toast(&ui, if muted { "Chat dibisukan (Mute)" } else { "Notifikasi chat diaktifkan" });
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{WA_BASE}/chat/mute"), json!({ "chat": cid, "muted": muted }), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w2.upgrade() {
                            poll_wa(&ui, true);
                        }
                    });
                });
            }
        }
    });

    wa.on_toggle_pin({
        let w = ui.as_weak();
        move |chat, pinned| {
            let Some(ui) = w.upgrade() else { return };
            let cid = chat.to_string();
            if cid.is_empty() {
                return;
            }
            let g = ui.global::<WaG>();
            if g.get_open_chat_id().as_str() == cid.as_str() {
                g.set_open_chat_pinned(pinned);
            }
            WA_CHAT_META.with(|m| {
                if let Some(c) = m.borrow_mut().get_mut(&cid) {
                    c.pinned = pinned;
                }
            });
            controller::toast(&ui, if pinned { "Chat disematkan (Pin)" } else { "Pin chat dilepas" });
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{WA_BASE}/chat/pin"), json!({ "chat": cid, "pinned": pinned }), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w2.upgrade() {
                            poll_wa(&ui, true);
                        }
                    });
                });
            }
        }
    });

    wa.on_toggle_archive({
        let w = ui.as_weak();
        move |chat, archived| {
            let Some(ui) = w.upgrade() else { return };
            let cid = chat.to_string();
            if cid.is_empty() {
                return;
            }
            let g = ui.global::<WaG>();
            if g.get_open_chat_id().as_str() == cid.as_str() {
                g.set_open_chat_archived(archived);
            }
            WA_CHAT_META.with(|m| {
                if let Some(c) = m.borrow_mut().get_mut(&cid) {
                    c.archived = archived;
                }
            });
            controller::toast(&ui, if archived { "Chat diarsipkan" } else { "Dikeluarkan dari Arsip" });
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{WA_BASE}/chat/archive"), json!({ "chat": cid, "archived": archived }), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w2.upgrade() {
                            poll_wa(&ui, true);
                        }
                    });
                });
            }
        }
    });

    wa.on_set_reply({
        let w = ui.as_weak();
        move |id, sender, sender_jid, text| {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<WaG>();
            g.set_reply_id(id);
            g.set_reply_sender(sender);
            g.set_reply_sender_jid(sender_jid);
            g.set_reply_text(text);
        }
    });

    wa.on_clear_reply({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<WaG>();
            g.set_reply_id("".into());
            g.set_reply_sender("".into());
            g.set_reply_sender_jid("".into());
            g.set_reply_text("".into());
        }
    });

    wa.on_send({
        let w = ui.as_weak();
        move |text| {
            let Some(ui) = w.upgrade() else { return };
            let text = text.trim().to_string();
            let g = ui.global::<WaG>();
            let chat = g.get_open_chat_id().to_string();
            if text.is_empty() || chat.is_empty() {
                return;
            }
            let reply_id = g.get_reply_id().to_string();
            let reply_sender = g.get_reply_sender().to_string();
            let reply_sender_jid = g.get_reply_sender_jid().to_string();
            let reply_text = g.get_reply_text().to_string();
            g.set_reply_id("".into());
            g.set_reply_sender("".into());
            g.set_reply_sender_jid("".into());
            g.set_reply_text("".into());

            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(
                        &format!("{WA_BASE}/send"),
                        json!({
                            "chat": chat,
                            "text": text,
                            "reply_id": reply_id,
                            "reply_sender": reply_sender,
                            "reply_sender_jid": reply_sender_jid,
                            "reply_text": reply_text,
                        }),
                        18,
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        if let Err(e) = res {
                            controller::toast(&ui, &format!("Gagal kirim: {e}"));
                        }
                        poll_wa(&ui, true);
                    });
                });
            }
        }
    });

    wa.on_pick_media({
        let w = ui.as_weak();
        move |caption| {
            let Some(ui) = w.upgrade() else { return };
            let chat = ui.global::<WaG>().get_open_chat_id().to_string();
            if chat.is_empty() {
                return;
            }
            let cap = caption.trim().to_string();
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::ctl_pick::ask(&ui, "Kirim Foto / File ke WhatsApp", false, false, "Pictures", move |picked| {
                    let Some(paths) = picked else { return };
                    let Some(path) = paths.into_iter().next() else { return };
                    if let Some(ui) = w2.upgrade() {
                        controller::toast(&ui, "Mengunggah & mengirim media…");
                    }
                    let w3 = w2.clone();
                    crate::bg(move || {
                        let res = http_post_json(
                            &format!("{WA_BASE}/send_media"),
                            json!({ "chat": chat, "path": path, "caption": cap }),
                            45,
                        );
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = w3.upgrade() else { return };
                            match res {
                                Ok(_) => controller::toast(&ui, "Media terkirim"),
                                Err(e) => controller::toast(&ui, &format!("Gagal kirim media: {e}")),
                            }
                            poll_wa(&ui, true);
                        });
                    });
                });
            }
        }
    });

    wa.on_open_photo({
        let w = ui.as_weak();
        move |msg_id, media_path, thumb_path, caption, can_download| {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<WaG>();
            let mpath = media_path.to_string();
            let tpath = thumb_path.to_string();
            let mid = msg_id.to_string();
            let show_path = if !mpath.is_empty() { mpath.clone() } else { tpath.clone() };
            let is_thumb = mpath.is_empty();

            g.set_viewer_msg_id(msg_id);
            g.set_viewer_caption(caption);
            g.set_viewer_path(show_path.clone().into());
            g.set_viewer_is_thumb(is_thumb);
            if let Some(im) = load_scaled_image(&show_path, 960) {
                g.set_viewer_img(im);
                g.set_viewer_has_img(true);
            } else {
                g.set_viewer_has_img(false);
            }
            g.set_viewer_loading(is_thumb && can_download);
            g.set_viewer_open(true);

            // Auto-upgrade thumbnail -> full resolution when opening photo viewer!
            #[cfg(feature = "native")]
            if is_thumb && can_download && !mid.is_empty() {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{WA_BASE}/media/download"), json!({ "id": mid }), 30);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        let g = ui.global::<WaG>();
                        g.set_viewer_loading(false);
                        match res {
                            Ok(v) => {
                                if let Some(p) = v.get("path").and_then(|x| x.as_str()) {
                                    if !p.is_empty() {
                                        if let Some(im) = load_scaled_image(p, 960) {
                                            g.set_viewer_img(im);
                                            g.set_viewer_has_img(true);
                                            g.set_viewer_path(p.into());
                                            g.set_viewer_is_thumb(false);
                                        }
                                    }
                                }
                                poll_wa(&ui, true);
                            }
                            Err(e) => {
                                controller::toast(&ui, &format!("Foto tidak dapat diunduh: {e}"));
                            }
                        }
                    });
                });
            }
        }
    });

    wa.on_download_media({
        let w = ui.as_weak();
        move |msg_id| {
            let Some(ui) = w.upgrade() else { return };
            let mid = msg_id.to_string();
            if mid.is_empty() {
                return;
            }
            controller::toast(&ui, "Mengunduh media…");
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{WA_BASE}/media/download"), json!({ "id": mid }), 35);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(_) => controller::toast(&ui, "Media selesai diunduh"),
                            Err(e) => controller::toast(&ui, &format!("Gagal unduh: {e}")),
                        }
                        poll_wa(&ui, true);
                    });
                });
            }
        }
    });

    wa.on_save_viewer_photo({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let path = ui.global::<WaG>().get_viewer_path().to_string();
            if path.is_empty() {
                controller::toast(&ui, "Foto belum siap disimpan");
                return;
            }
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{WA_BASE}/media/save"), json!({ "path": path }), 8);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(_) => controller::toast(&ui, "Foto disimpan ke Pictures/WhatsApp"),
                            Err(e) => controller::toast(&ui, &format!("Gagal simpan: {e}")),
                        }
                    });
                });
            }
        }
    });

    wa.on_delete_msg({
        let w = ui.as_weak();
        move |msg_id, for_everyone| {
            let Some(ui) = w.upgrade() else { return };
            let chat = ui.global::<WaG>().get_open_chat_id().to_string();
            let mid = msg_id.to_string();
            if mid.is_empty() {
                return;
            }
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(
                        &format!("{WA_BASE}/message/delete"),
                        json!({ "chat": chat, "id": mid, "for_everyone": for_everyone }),
                        12,
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(_) => controller::toast(&ui, if for_everyone { "Pesan ditarik untuk semua" } else { "Pesan dihapus" }),
                            Err(e) => controller::toast(&ui, &e),
                        }
                        poll_wa(&ui, true);
                    });
                });
            }
        }
    });

    wa.on_new_chat({
        let w = ui.as_weak();
        move |target| {
            let Some(ui) = w.upgrade() else { return };
            let target = target.trim().to_string();
            if target.is_empty() {
                return;
            }
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{WA_BASE}/newchat"), json!({ "target": target }), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(v) => {
                                if let Some(cid) = v.get("chat").and_then(|x| x.as_str()) {
                                    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(cid);
                                    let g = ui.global::<WaG>();
                                    g.set_open_chat_id(cid.into());
                                    g.set_open_chat_name(name.into());
                                    g.set_open_chat_initial(initial_of(name));
                                    g.set_open_chat_group(false);
                                    poll_wa(&ui, true);
                                }
                            }
                            Err(e) => controller::toast(&ui, &e),
                        }
                    });
                });
            }
        }
    });

    wa.on_play_voice({
        let w = ui.as_weak();
        move |path| {
            let Some(ui) = w.upgrade() else { return };
            let p = PathBuf::from(path.as_str());
            if p.exists() {
                crate::ctl_audio::play_tube_local(&ui, &p, "Voice Note WhatsApp", "WhatsApp", None);
            } else {
                controller::toast(&ui, "Audio sedang diunduh…");
            }
        }
    });

    // ---------------- Telegram callbacks ----------------
    let tg = ui.global::<TgG>();
    tg.on_refresh({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            #[cfg(feature = "native")]
            crate::bg(|| {
                let _ = http_post_json(&format!("{TG_BASE}/refresh"), json!({}), 10);
            });
            poll_tg(&ui, true);
        }
    });

    tg.on_save_config({
        let w = ui.as_weak();
        move |api_id, api_hash| {
            let Some(ui) = w.upgrade() else { return };
            let api_id = api_id.trim().to_string();
            let api_hash = api_hash.trim().to_string();
            ui.global::<TgG>().set_busy(true);
            ui.global::<TgG>().set_error("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(
                        &format!("{TG_BASE}/auth/config"),
                        json!({ "api_id": api_id, "api_hash": api_hash }),
                        10,
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        ui.global::<TgG>().set_busy(false);
                        if let Err(e) = res {
                            ui.global::<TgG>().set_error(e.into());
                        } else {
                            controller::toast(&ui, "Konfigurasi API Telegram tersimpan");
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_request_qr({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<TgG>().set_busy(true);
            ui.global::<TgG>().set_error("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/auth/qr"), json!({}), 15);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        ui.global::<TgG>().set_busy(false);
                        if let Err(e) = res {
                            ui.global::<TgG>().set_error(e.into());
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_submit_phone({
        let w = ui.as_weak();
        move |phone| {
            let Some(ui) = w.upgrade() else { return };
            let phone = phone.trim().to_string();
            if phone.is_empty() {
                controller::toast(&ui, "Masukkan nomor HP Telegram dulu");
                return;
            }
            ui.global::<TgG>().set_busy(true);
            ui.global::<TgG>().set_error("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/auth/phone"), json!({ "phone": phone }), 20);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        ui.global::<TgG>().set_busy(false);
                        if let Err(e) = res {
                            ui.global::<TgG>().set_error(e.into());
                        } else {
                            controller::toast(&ui, "Kode OTP dikirim ke Telegram Anda");
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_submit_code({
        let w = ui.as_weak();
        move |code| {
            let Some(ui) = w.upgrade() else { return };
            let code = code.trim().to_string();
            if code.is_empty() {
                return;
            }
            ui.global::<TgG>().set_busy(true);
            ui.global::<TgG>().set_error("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/auth/code"), json!({ "code": code }), 20);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        ui.global::<TgG>().set_busy(false);
                        if let Err(e) = res {
                            ui.global::<TgG>().set_error(e.into());
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_submit_password({
        let w = ui.as_weak();
        move |pw| {
            let Some(ui) = w.upgrade() else { return };
            let pw = pw.to_string();
            if pw.is_empty() {
                return;
            }
            ui.global::<TgG>().set_busy(true);
            ui.global::<TgG>().set_error("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/auth/password"), json!({ "password": pw }), 20);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        ui.global::<TgG>().set_busy(false);
                        if let Err(e) = res {
                            ui.global::<TgG>().set_error(e.into());
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_logout({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<TgG>().set_busy(true);
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{TG_BASE}/auth/logout"), json!({}), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        let g = ui.global::<TgG>();
                        g.set_busy(false);
                        g.set_open_chat_id("".into());
                        g.set_chats(ModelRc::new(VecModel::from(Vec::<ChatListRow>::new())));
                        g.set_messages(ModelRc::new(VecModel::from(Vec::<ChatMsgRow>::new())));
                        controller::toast(&ui, "Telegram keluar");
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_search({
        let w = ui.as_weak();
        move |q| {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<TgG>().set_query(q);
            poll_tg(&ui, true);
        }
    });

    tg.on_set_tab({
        let w = ui.as_weak();
        move |tab| {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<TgG>().set_tab(tab);
            poll_tg(&ui, true);
        }
    });

    tg.on_open_chat({
        let w = ui.as_weak();
        move |id, name, is_group| {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<TgG>();
            g.set_open_chat_id(id);
            g.set_open_chat_initial(initial_of(name.as_str()));
            g.set_open_chat_name(name);
            g.set_open_chat_group(is_group);
            g.set_reply_id("".into());
            g.set_reply_sender("".into());
            g.set_reply_text("".into());
            g.set_viewer_open(false);
            g.set_messages(ModelRc::new(VecModel::from(Vec::<ChatMsgRow>::new())));
            TG_LAST_MSG_ID.with(|l| l.borrow_mut().clear());
            sync_open_tg_header(&ui);
            poll_tg(&ui, true);
        }
    });

    tg.on_close_chat({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<TgG>();
            g.set_viewer_open(false);
            g.set_reply_id("".into());
            g.set_open_chat_id("".into());
            poll_tg(&ui, true);
        }
    });

    tg.on_toggle_mute({
        let w = ui.as_weak();
        move |chat, muted| {
            let Some(ui) = w.upgrade() else { return };
            let cid = chat.to_string();
            if cid.is_empty() {
                return;
            }
            let g = ui.global::<TgG>();
            if g.get_open_chat_id().as_str() == cid.as_str() {
                g.set_open_chat_muted(muted);
            }
            TG_CHAT_META.with(|m| {
                if let Some(c) = m.borrow_mut().get_mut(&cid) {
                    c.muted = muted;
                }
            });
            controller::toast(&ui, if muted { "Chat Telegram dibisukan" } else { "Notifikasi Telegram aktif" });
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{TG_BASE}/chat/mute"), json!({ "chat": cid, "muted": muted }), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w2.upgrade() {
                            poll_tg(&ui, true);
                        }
                    });
                });
            }
        }
    });

    tg.on_toggle_pin({
        let w = ui.as_weak();
        move |chat, pinned| {
            let Some(ui) = w.upgrade() else { return };
            let cid = chat.to_string();
            if cid.is_empty() {
                return;
            }
            let g = ui.global::<TgG>();
            if g.get_open_chat_id().as_str() == cid.as_str() {
                g.set_open_chat_pinned(pinned);
            }
            TG_CHAT_META.with(|m| {
                if let Some(c) = m.borrow_mut().get_mut(&cid) {
                    c.pinned = pinned;
                }
            });
            controller::toast(&ui, if pinned { "Chat disematkan (Pin)" } else { "Pin dilepas" });
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{TG_BASE}/chat/pin"), json!({ "chat": cid, "pinned": pinned }), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w2.upgrade() {
                            poll_tg(&ui, true);
                        }
                    });
                });
            }
        }
    });

    tg.on_toggle_archive({
        let w = ui.as_weak();
        move |chat, archived| {
            let Some(ui) = w.upgrade() else { return };
            let cid = chat.to_string();
            if cid.is_empty() {
                return;
            }
            let g = ui.global::<TgG>();
            if g.get_open_chat_id().as_str() == cid.as_str() {
                g.set_open_chat_archived(archived);
            }
            TG_CHAT_META.with(|m| {
                if let Some(c) = m.borrow_mut().get_mut(&cid) {
                    c.archived = archived;
                }
            });
            controller::toast(&ui, if archived { "Chat diarsipkan" } else { "Dikeluarkan dari Arsip" });
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let _ = http_post_json(&format!("{TG_BASE}/chat/archive"), json!({ "chat": cid, "archived": archived }), 10);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = w2.upgrade() {
                            poll_tg(&ui, true);
                        }
                    });
                });
            }
        }
    });

    tg.on_set_reply({
        let w = ui.as_weak();
        move |id, sender, text| {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<TgG>();
            g.set_reply_id(id);
            g.set_reply_sender(sender);
            g.set_reply_text(text);
        }
    });

    tg.on_clear_reply({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<TgG>();
            g.set_reply_id("".into());
            g.set_reply_sender("".into());
            g.set_reply_text("".into());
        }
    });

    tg.on_send({
        let w = ui.as_weak();
        move |text| {
            let Some(ui) = w.upgrade() else { return };
            let text = text.trim().to_string();
            let g = ui.global::<TgG>();
            let chat = g.get_open_chat_id().to_string();
            if text.is_empty() || chat.is_empty() {
                return;
            }
            let reply_id = g.get_reply_id().to_string();
            let reply_sender = g.get_reply_sender().to_string();
            let reply_text = g.get_reply_text().to_string();
            g.set_reply_id("".into());
            g.set_reply_sender("".into());
            g.set_reply_text("".into());
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(
                        &format!("{TG_BASE}/send"),
                        json!({
                            "chat": chat,
                            "text": text,
                            "reply_id": reply_id,
                            "reply_sender": reply_sender,
                            "reply_text": reply_text,
                        }),
                        18,
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        if let Err(e) = res {
                            controller::toast(&ui, &format!("Gagal kirim: {e}"));
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_pick_media({
        let w = ui.as_weak();
        move |caption| {
            let Some(ui) = w.upgrade() else { return };
            let chat = ui.global::<TgG>().get_open_chat_id().to_string();
            if chat.is_empty() {
                return;
            }
            let cap = caption.trim().to_string();
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::ctl_pick::ask(&ui, "Kirim Foto / File ke Telegram", false, false, "Pictures", move |picked| {
                    let Some(paths) = picked else { return };
                    let Some(path) = paths.into_iter().next() else { return };
                    if let Some(ui) = w2.upgrade() {
                        controller::toast(&ui, "Mengunggah & mengirim ke Telegram…");
                    }
                    let w3 = w2.clone();
                    crate::bg(move || {
                        let res = http_post_json(
                            &format!("{TG_BASE}/send_media"),
                            json!({ "chat": chat, "path": path, "caption": cap }),
                            60,
                        );
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = w3.upgrade() else { return };
                            match res {
                                Ok(_) => controller::toast(&ui, "Media Telegram terkirim"),
                                Err(e) => controller::toast(&ui, &format!("Gagal kirim media: {e}")),
                            }
                            poll_tg(&ui, true);
                        });
                    });
                });
            }
        }
    });

    tg.on_open_photo({
        let w = ui.as_weak();
        move |msg_id, media_path, caption, can_download| {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<TgG>();
            let chat = g.get_open_chat_id().to_string();
            let mpath = media_path.to_string();
            let mid = msg_id.to_string();

            g.set_viewer_msg_id(msg_id);
            g.set_viewer_caption(caption);
            g.set_viewer_path(mpath.clone().into());
            if let Some(im) = load_scaled_image(&mpath, 960) {
                g.set_viewer_img(im);
                g.set_viewer_has_img(true);
                g.set_viewer_loading(false);
            } else {
                g.set_viewer_has_img(false);
                g.set_viewer_loading(can_download);
            }
            g.set_viewer_open(true);

            #[cfg(feature = "native")]
            if mpath.is_empty() && can_download && !mid.is_empty() {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/media/download"), json!({ "chat": chat, "id": mid }), 35);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        let g = ui.global::<TgG>();
                        g.set_viewer_loading(false);
                        match res {
                            Ok(v) => {
                                if let Some(p) = v.get("path").and_then(|x| x.as_str()) {
                                    if !p.is_empty() {
                                        if let Some(im) = load_scaled_image(p, 960) {
                                            g.set_viewer_img(im);
                                            g.set_viewer_has_img(true);
                                            g.set_viewer_path(p.into());
                                        }
                                    }
                                }
                                poll_tg(&ui, true);
                            }
                            Err(e) => controller::toast(&ui, &format!("Gagal unduh foto: {e}")),
                        }
                    });
                });
            }
        }
    });

    tg.on_download_media({
        let w = ui.as_weak();
        move |msg_id| {
            let Some(ui) = w.upgrade() else { return };
            let chat = ui.global::<TgG>().get_open_chat_id().to_string();
            let mid = msg_id.to_string();
            if mid.is_empty() {
                return;
            }
            controller::toast(&ui, "Mengunduh media Telegram…");
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/media/download"), json!({ "chat": chat, "id": mid }), 40);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(_) => controller::toast(&ui, "Media Telegram selesai diunduh"),
                            Err(e) => controller::toast(&ui, &format!("Gagal unduh: {e}")),
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_save_viewer_photo({
        let w = ui.as_weak();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let path = ui.global::<TgG>().get_viewer_path().to_string();
            if path.is_empty() {
                controller::toast(&ui, "Foto belum siap disimpan");
                return;
            }
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/media/save"), json!({ "path": path }), 8);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(_) => controller::toast(&ui, "Foto disimpan ke Pictures/Telegram"),
                            Err(e) => controller::toast(&ui, &format!("Gagal simpan: {e}")),
                        }
                    });
                });
            }
        }
    });

    tg.on_delete_msg({
        let w = ui.as_weak();
        move |msg_id, for_everyone| {
            let Some(ui) = w.upgrade() else { return };
            let chat = ui.global::<TgG>().get_open_chat_id().to_string();
            let mid = msg_id.to_string();
            if mid.is_empty() {
                return;
            }
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(
                        &format!("{TG_BASE}/message/delete"),
                        json!({ "chat": chat, "id": mid, "for_everyone": for_everyone }),
                        12,
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(_) => controller::toast(&ui, if for_everyone { "Pesan dihapus untuk semua" } else { "Pesan dihapus" }),
                            Err(e) => controller::toast(&ui, &e),
                        }
                        poll_tg(&ui, true);
                    });
                });
            }
        }
    });

    tg.on_play_voice({
        let w = ui.as_weak();
        move |path| {
            let Some(ui) = w.upgrade() else { return };
            let p = PathBuf::from(path.as_str());
            if p.exists() {
                crate::ctl_audio::play_tube_local(&ui, &p, "Voice Note Telegram", "Telegram", None);
            } else {
                controller::toast(&ui, "Audio sedang diunduh…");
            }
        }
    });

    tg.on_new_chat({
        let w = ui.as_weak();
        move |target| {
            let Some(ui) = w.upgrade() else { return };
            let target = target.trim().to_string();
            if target.is_empty() {
                return;
            }
            #[cfg(feature = "native")]
            {
                let w2 = ui.as_weak();
                crate::bg(move || {
                    let res = http_post_json(&format!("{TG_BASE}/newchat"), json!({ "target": target }), 12);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = w2.upgrade() else { return };
                        match res {
                            Ok(v) => {
                                if let Some(cid) = v.get("chat").and_then(|x| x.as_str()) {
                                    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(cid);
                                    let g = ui.global::<TgG>();
                                    g.set_open_chat_id(cid.into());
                                    g.set_open_chat_name(name.into());
                                    g.set_open_chat_initial(initial_of(name));
                                    g.set_open_chat_group(false);
                                    poll_tg(&ui, true);
                                }
                            }
                            Err(e) => controller::toast(&ui, &e),
                        }
                    });
                });
            }
        }
    });
}

pub fn timer(ui: &AppWindow, _st: &Shared) -> slint::Timer {
    let w = ui.as_weak();
    let t = slint::Timer::default();
    let tick = std::cell::Cell::new(0u32);
    t.start(slint::TimerMode::Repeated, Duration::from_millis(2500), move || {
        let Some(ui) = w.upgrade() else { return };
        let k = tick.get();
        tick.set(k.wrapping_add(1));
        let sh = ui.global::<Shell>();
        let app_open = sh.get_app_open();
        let app_id = sh.get_app_id();
        if app_open && app_id == "wa" {
            poll_wa(&ui, false);
        } else if k % 2 == 0 {
            poll_wa(&ui, false);
        }
        if app_open && app_id == "tg" {
            poll_tg(&ui, false);
        } else if k % 2 == 1 {
            poll_tg(&ui, false);
        }
    });
    t
}
