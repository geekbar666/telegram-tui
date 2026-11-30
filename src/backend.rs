// Telegram side of telegram-tui: login, dialogs, history, updates, media, invites.
// Everything the UI needs arrives as plain `Ev` values; the UI talks back with `Cmd`.
use std::{io, path::PathBuf, time::Duration};

use chrono::{Local, TimeZone};
use grammers_client::{
    Client, InvocationError,
    media::{Document, Media, Photo, PhotoSize},
    message::{InputMessage, Message},
    peer::Peer,
    session::types::{PeerId, PeerKind, PeerRef},
    tl,
    update::Update,
};
use image::DynamicImage;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::find_invites;

pub const PAGE: usize = 50;

/// our own display name, set once after login
static ME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static ME_PEER: std::sync::OnceLock<Peer> = std::sync::OnceLock::new();

#[derive(Clone)]
pub enum Dl { Photo(Photo), Doc(Document), Thumb(PhotoSize) }

#[derive(Clone)]
pub struct Img {
    pub src: String,
    /// the still picture (photo, or a video's preview frame)
    pub dl: Dl,
    pub w: u32,
    pub h: u32,
    pub name: String,
    /// playable video (autoplays muted inline); None for pictures
    pub video: Option<Dl>,
}

/// videos up to this size autoplay
pub const VIDEO_MAX: usize = 25 * 1024 * 1024;

pub struct Msg {
    pub id: String,
    pub ts: i64,
    pub time: String,
    pub author: String,
    pub reply: Option<String>,
    pub reply_id: Option<i32>,
    pub text: String,
    pub images: Vec<Img>,
    pub invites: Vec<String>,
    /// profile picture: (image cache key "av:<id>", whose picture if this message carried it)
    pub av: Option<(String, Option<Peer>)>,
    /// sent by us (read receipts, Edit)
    pub out: bool,
    pub edited: bool,
    /// (emoji, count, chosen by us)
    pub reactions: Vec<(String, i32, bool)>,
    /// the message text exactly as sent (for Edit / Copy)
    pub raw_text: String,
    /// voice message / audio file: play button + timer
    pub voice: Option<Voice>,
}

#[derive(Clone)]
pub struct Voice { pub src: String, pub dl: Dl, pub dur: f64, pub name: String }

pub fn reactions_of(r: &tl::enums::MessageReactions) -> Vec<(String, i32, bool)> {
    let r: tl::types::MessageReactions = r.clone().into();
    r.results.into_iter().filter_map(|c| {
        let c: tl::types::ReactionCount = c.into();
        let e = match c.reaction {
            tl::enums::Reaction::Emoji(e) => e.emoticon,
            tl::enums::Reaction::CustomEmoji(_) => "✦".into(),
            tl::enums::Reaction::Paid => "⭐".into(),
            tl::enums::Reaction::Empty => return None,
        };
        Some((e, c.count, c.chosen_order.is_some()))
    }).collect()
}

pub struct ChatInfo { pub id: String, pub name: String, pub pref: PeerRef, pub kind: u8, pub unread: i32, pub read_out: i32 }

pub struct InvInfo { pub name: String, pub members: Option<u64>, pub online: Option<u64>, pub id: Option<String>, pub kind: String }

/// what the profile popup shows: rows are (value, label) like Telegram's info list
pub struct ProfileInfo {
    pub status: String,
    pub rows: Vec<(String, String)>,
    /// chat to open with the Message/Open button: (chat key, name, ref)
    pub open: Option<(String, String, PeerRef)>,
    pub is_user: bool,
}

pub struct MeInfo { pub key: String, pub first: String, pub last: String, pub phone: String, pub username: String, pub bio: String, pub peer: Peer }

pub struct SessionInfo { pub hash: i64, pub current: bool, pub device: String, pub app: String, pub place: String, pub active: String }

pub struct Attach { pub name: String, pub mime: String, pub data: Vec<u8> }

pub enum Ev {
    Status(String),
    Error(String),
    Dialogs(Vec<ChatInfo>),
    Messages(String, Vec<Msg>),
    Older(String, Vec<Msg>),
    New(String, Msg, bool),
    Edited(String, Msg),
    Deleted(Option<String>, Vec<String>),
    Img(String, Option<DynamicImage>),
    VideoReady(String, PathBuf),
    VideoFailed(String),
    /// download failed (not "no photo"): allowed to retry
    ImgFailed(String),
    /// None = not a joinable chat (a user/bot link), Some(None) = invalid invite
    Invite(String, Option<Option<InvInfo>>),
    Joined(String, Option<String>),
    /// chat deleted / left: drop it from the list
    ChatGone(String),
    Call(Option<crate::calls::CallUi>),
    CallGone,
    Profile(String, ProfileInfo),
    /// (chat, who, typing?)
    Typing(String, String, bool),
    /// our messages up to this id were read
    ReadOut(String, i32),
    /// (chat, "online" / "last seen …")
    Presence(String, String),
    Reactions(String, String, Vec<(String, i32, bool)>),
    Me(MeInfo),
    /// [last seen, profile photo]: 0 everybody, 1 my contacts, 2 nobody
    Privacy([u8; 2]),
    Sessions(Vec<SessionInfo>),
    LoggedOut,
    /// a line for the open Settings page (e.g. "profile photo updated")
    SettingsMsg(String),
}

pub enum Cmd {
    Dialogs,
    Fetch(String, PeerRef),
    FetchBefore(String, PeerRef, i32),
    Send(String, PeerRef, String, Option<Attach>, Option<i32>),
    Delete(String, PeerRef, i32),
    /// delete a chat from the list (DMs: true = for both sides too; groups/channels: leave)
    DeleteChat(String, PeerRef, bool),
    Edit(String, PeerRef, i32, String),
    React(PeerRef, i32, Option<String>),
    Typing(PeerRef),
    /// someone's online / last seen
    Presence(String, PeerRef),
    Img(String, Dl),
    Avatar(String, Peer),
    BigAvatar(String, Peer),
    Me,
    SaveName(String, String),
    SaveUsername(String),
    SaveBio(String),
    /// new profile photo (image file bytes, already JPEG)
    SetPhoto(Vec<u8>),
    GetPrivacy,
    SetPrivacy(u8, u8),
    Sessions,
    EndSession(i64),
    LogOut,
    Profile(String, Peer),
    OpenImg(String, Dl),
    Video(String, Dl),
    InviteInfo(String),
    Join(String),
    MarkRead(PeerRef),
}

pub fn chat_key(id: PeerId) -> String { id.bot_api_dialog_id_unchecked().to_string() }

fn peer_kind(p: &Peer) -> (u8, &'static str) {
    match p {
        Peer::User(_) => (0, "USER"),
        Peer::Channel(_) => (2, "CHANNEL"),
        Peer::Group(_) | Peer::Community(_) => (1, "GROUP"),
    }
}

fn fmt_time(ts: i64) -> String {
    match Local.timestamp_opt(ts, 0).single() {
        Some(dt) => {
            let fmt = if dt.date_naive() == Local::now().date_naive() { "%H:%M" } else { "%Y-%m-%d %H:%M" };
            dt.format(fmt).to_string()
        }
        None => String::new(),
    }
}

fn photo_dims(p: &Photo) -> (u32, u32) {
    let mut best = (0, 0);
    if let Some(tl::enums::Photo::Photo(ph)) = &p.raw.photo {
        for s in &ph.sizes {
            let wh = match s {
                tl::enums::PhotoSize::Size(s) => (s.w, s.h),
                tl::enums::PhotoSize::Progressive(s) => (s.w, s.h),
                tl::enums::PhotoSize::PhotoCachedSize(s) => (s.w, s.h),
                _ => (0, 0),
            };
            if wh.0 > best.0 { best = wh; }
        }
    }
    (best.0.max(0) as u32, best.1.max(0) as u32)
}

fn doc_label(d: &Document) -> String {
    let mime = d.mime_type().unwrap_or("");
    let name = d.name().filter(|n| !n.is_empty()).map(String::from);
    if mime.starts_with("video/") { format!("[video{}]", name.map(|n| format!(": {n}")).unwrap_or_default()) }
    else if mime.starts_with("audio/") { format!("[audio{}]", name.map(|n| format!(": {n}")).unwrap_or_default()) }
    else { format!("[file: {}]", name.unwrap_or_else(|| "file".into())) }
}

pub fn convert(m: &Message) -> Msg {
    let chat = chat_key(m.peer_id());
    let id = m.id();
    // own messages often carry no sender: use our name; unknown senders are filled in by the UI
    let author = if m.outgoing() && !m.post() {
        ME.get().cloned().unwrap_or_else(|| "You".into())
    } else {
        m.sender().and_then(|p| p.name()).filter(|n| !n.is_empty()).map(String::from)
            .or(m.post_author().map(String::from))
            .or(if m.sender_id().is_none() { m.peer().and_then(|p| p.name()).filter(|n| !n.is_empty()).map(String::from) } else { None })
            .unwrap_or_default()
    };
    let ts = m.date().as_second();
    let mut text = m.text().to_string();
    let mut images = vec![];
    let mut voice = None;
    let src = format!("{chat}:{id}");
    let note = |t: String, text: &mut String| { if !text.is_empty() { text.push('\n'); } text.push_str(&t); };
    match m.media() {
        Some(Media::Photo(p)) => {
            let (w, h) = photo_dims(&p);
            images.push(Img { src, dl: Dl::Photo(p), w, h, name: "photo".into(), video: None });
        }
        Some(Media::Sticker(s)) => {
            let d = s.document;
            let mime = d.mime_type().unwrap_or("").to_string();
            if mime == "image/webp" || mime == "video/webm" || mime == "application/x-tgsticker" {
                let (w, h) = d.resolution().map(|(w, h)| (w as u32, h as u32)).unwrap_or((256, 256));
                // stickers are drawn small
                let sc = (160.0 / w.max(h).max(1) as f64).min(1.0);
                let (w, h) = ((w as f64 * sc) as u32, (h as f64 * sc) as u32);
                if mime == "video/webm" || mime == "application/x-tgsticker" {
                    let still = d.thumbs().into_iter().max_by_key(|t| t.size()).map(Dl::Thumb).unwrap_or(Dl::Doc(d.clone()));
                    images.push(Img { src, dl: still, w, h, name: "sticker".into(), video: Some(Dl::Doc(d)) });
                } else {
                    images.push(Img { src, dl: Dl::Doc(d), w, h, name: "sticker".into(), video: None });
                }
            } else {
                note("[sticker]".into(), &mut text);
            }
        }
        Some(Media::Document(d)) if d.mime_type().is_some_and(|t| t.starts_with("audio/")) => {
            let name = d.audio_title().map(String::from).or(d.name().map(String::from)).unwrap_or_default();
            let voice_note = name.is_empty();
            voice = Some(Voice { src: src.clone(), dl: Dl::Doc(d.clone()), dur: d.duration().unwrap_or(0.0), name: if voice_note { String::new() } else { name } });
        }
        Some(Media::Document(d)) => {
            let mime = d.mime_type().unwrap_or("").to_string();
            let small = d.size().is_some_and(|s| s < 8 * 1024 * 1024);
            let (w, h) = d.resolution().map(|(w, h)| (w as u32, h as u32)).unwrap_or((0, 0));
            let playable = mime.starts_with("video/") && d.size().is_some_and(|s| s <= VIDEO_MAX);
            if mime.starts_with("image/") && mime != "image/gif" && small {
                images.push(Img { src, dl: Dl::Doc(d.clone()), w, h, name: d.name().unwrap_or("image").to_string(), video: None });
            } else if playable {
                // GIFs, videos, round video messages: still preview first, then autoplay
                let still = d.thumbs().into_iter().max_by_key(|t| t.size()).map(Dl::Thumb).unwrap_or(Dl::Doc(d.clone()));
                images.push(Img { src, dl: still, w, h, name: "video".into(), video: Some(Dl::Doc(d.clone())) });
            } else {
                note(doc_label(&d), &mut text);
                if let Some(t) = d.thumbs().into_iter().max_by_key(|t| t.size()) {
                    images.push(Img { src, dl: Dl::Thumb(t), w, h, name: "preview".into(), video: None });
                }
            }
        }
        Some(Media::Poll(_)) => note("[poll]".into(), &mut text),
        Some(Media::Contact(c)) => note(format!("[contact: {} {}]", c.first_name(), c.last_name()), &mut text),
        Some(Media::Geo(_)) | Some(Media::GeoLive(_)) | Some(Media::Venue(_)) => note("[location]".into(), &mut text),
        Some(Media::Dice(d)) => note(d.emoji().to_string(), &mut text),
        _ => {}
    }
    if text.is_empty() && images.is_empty() && voice.is_none() {
        text = match m.action() {
            Some(tl::enums::MessageAction::PhoneCall(a)) => {
                let kind = if a.video { "video call" } else { "call" };
                let dur = a.duration.filter(|d| *d > 0).map(|d| format!(" ({}:{:02})", d / 60, d % 60)).unwrap_or_default();
                match (&a.reason, m.outgoing()) {
                    (Some(tl::enums::PhoneCallDiscardReason::Missed), false) => format!("📞 Missed {kind}"),
                    (Some(tl::enums::PhoneCallDiscardReason::Missed), true) => format!("📞 Cancelled {kind}"),
                    (Some(tl::enums::PhoneCallDiscardReason::Busy), true) => format!("📞 Declined {kind}"),
                    (Some(tl::enums::PhoneCallDiscardReason::Busy), false) => format!("📞 Declined {kind}"),
                    (_, true) => format!("📞 Outgoing {kind}{dur}"),
                    (_, false) => format!("📞 Incoming {kind}{dur}"),
                }
            }
            Some(_) => "[service message]".into(),
            None => "[…]".into(),
        };
    }
    let edited = m.edit_date().is_some() && !m.edit_hide();
    let reactions = match &m.raw { tl::enums::Message::Message(x) => x.reactions.as_ref().map(reactions_of).unwrap_or_default(), _ => vec![] };
    let invites = find_invites(m.text());
    // whose picture: us for our own messages, else the sender, else the chat (DMs, channel posts)
    // live updates often carry only the sender's id (no full peer): keep the id as the key and let
    // the UI use a peer it saw earlier, instead of falling back to the chat (wrong picture/name)
    let av = if m.outgoing() && !m.post() {
        ME_PEER.get().map(|p| (format!("av:{}", chat_key(p.id())), Some(p.clone())))
    } else if let Some(sid) = m.sender_id() {
        Some((format!("av:{}", chat_key(sid)), m.sender().cloned()))
    } else {
        // channel posts: the channel itself
        m.peer().map(|p| (format!("av:{}", chat_key(p.id())), Some(p.clone())))
    };
    Msg { id: id.to_string(), ts, time: fmt_time(ts), author, reply: None, reply_id: m.reply_to_message_id(), text, images, invites, av,
          out: m.outgoing(), edited, reactions, raw_text: m.text().to_string(), voice }
}

fn err_text(e: &InvocationError) -> String {
    let s = e.to_string();
    if s.contains("INVITE_REQUEST_SENT") { "join request sent: an admin has to approve it".into() }
    else if s.contains("INVITE_HASH_EXPIRED") || s.contains("INVITE_HASH_INVALID") { "this invite is invalid or expired".into() }
    else if s.contains("CHANNELS_TOO_MUCH") { "you're in too many groups/channels already".into() }
    else if s.contains("FLOOD_WAIT") { format!("Telegram says slow down ({s})") }
    else { s }
}

async fn load_dialogs(client: &Client) -> Result<Vec<ChatInfo>, InvocationError> {
    let mut it = client.iter_dialogs();
    let mut out = vec![];
    while let Some(d) = it.next().await? {
        let (kind, _) = peer_kind(d.peer());
        let (unread, read_out) = match &d.raw { tl::enums::Dialog::Dialog(x) => (x.unread_count, x.read_outbox_max_id), _ => (0, 0) };
        let name = d.peer().name().filter(|n| !n.is_empty()).unwrap_or("Deleted account").to_string();
        out.push(ChatInfo { id: chat_key(d.peer_id()), name, pref: d.peer_ref(), kind, unread, read_out });
        if out.len() >= 400 { break; }
    }
    Ok(out)
}

async fn history(client: &Client, pref: PeerRef, before: Option<i32>) -> Result<Vec<Msg>, InvocationError> {
    let mut it = client.iter_messages(pref).limit(PAGE);
    if let Some(b) = before { it = it.offset_id(b); }
    let mut out = vec![];
    while let Some(m) = it.next().await? { out.push(convert(&m)); }
    out.reverse();
    Ok(out)
}

async fn download(client: &Client, dl: &Dl) -> Result<Vec<u8>, InvocationError> {
    let mut it = match dl {
        Dl::Photo(p) => client.iter_download(p),
        Dl::Doc(d) => client.iter_download(d),
        Dl::Thumb(t) => client.iter_download(t),
    };
    let mut out = vec![];
    while let Some(chunk) = it.next().await? { out.extend(chunk); }
    Ok(out)
}

// square crop + round mask (outside the circle becomes the black background)
fn round(img: DynamicImage) -> DynamicImage {
    let side = img.width().min(img.height());
    let mut sq = img.crop_imm((img.width() - side) / 2, (img.height() - side) / 2, side, side).to_rgba8();
    let r = side as f64 / 2.0;
    for (x, y, p) in sq.enumerate_pixels_mut() {
        let (dx, dy) = (x as f64 + 0.5 - r, y as f64 + 0.5 - r);
        let d = (dx * dx + dy * dy).sqrt();
        if d > r { *p = image::Rgba([0, 0, 0, 255]); }
        else if d > r - 1.0 {
            // soft edge
            let a = r - d;
            for c in 0..3 { p.0[c] = (p.0[c] as f64 * a) as u8; }
        }
    }
    DynamicImage::ImageRgba8(sq)
}

fn privacy_level(rules: &[tl::enums::PrivacyRule]) -> u8 {
    use tl::enums::PrivacyRule as R;
    if rules.iter().any(|r| matches!(r, R::PrivacyValueAllowAll)) { 0 }
    else if rules.iter().any(|r| matches!(r, R::PrivacyValueAllowContacts)) { 1 }
    else { 2 }
}

async fn me_info(client: &Client) -> Option<MeInfo> {
    let me = client.get_me().await.ok()?;
    let peer = Peer::User(me.clone());
    let (mut first, mut last, mut phone, mut username) = (String::new(), String::new(), String::new(), String::new());
    if let tl::enums::User::User(x) = &me.raw {
        first = x.first_name.clone().unwrap_or_default();
        last = x.last_name.clone().unwrap_or_default();
        phone = x.phone.clone().map(|p| format!("+{p}")).unwrap_or_default();
        username = x.username.clone().unwrap_or_default();
    }
    let mut bio = String::new();
    if let Ok(Some(pref)) = peer.to_ref().await {
        if let Ok(tl::enums::users::UserFull::Full(full)) = client.invoke(&tl::functions::users::GetFullUser { id: pref.into() }).await {
            let tl::enums::UserFull::Full(f) = full.full_user;
            bio = f.about.unwrap_or_default();
        }
    }
    Some(MeInfo { key: format!("av:{}", chat_key(peer.id())), first, last, phone, username, bio, peer })
}

fn last_seen(s: Option<&tl::enums::UserStatus>) -> String {
    use tl::enums::UserStatus as S;
    match s {
        Some(S::Online(_)) => "online".into(),
        Some(S::Offline(o)) => {
            match Local.timestamp_opt(o.was_online as i64, 0).single() {
                Some(dt) if dt.date_naive() == Local::now().date_naive() => format!("last seen at {}", dt.format("%H:%M")),
                Some(dt) if (Local::now().date_naive() - dt.date_naive()).num_days() == 1 => format!("last seen yesterday at {}", dt.format("%H:%M")),
                Some(dt) => format!("last seen {}", dt.format("%Y-%m-%d")),
                None => "last seen recently".into(),
            }
        }
        Some(S::Recently(_)) => "last seen recently".into(),
        Some(S::LastWeek(_)) => "last seen within a week".into(),
        Some(S::LastMonth(_)) => "last seen within a month".into(),
        _ => "last seen a long time ago".into(),
    }
}

async fn profile(client: &Client, peer: &Peer) -> ProfileInfo {
    let pref = peer.to_ref().await.ok().flatten();
    let key = chat_key(peer.id());
    let name = peer.name().unwrap_or("?").to_string();
    let mut rows = vec![];
    match peer {
        Peer::User(u) => {
            let mut status = String::new();
            if let tl::enums::User::User(x) = &u.raw {
                status = if x.is_self { "you".into() } else if x.bot { "bot".into() } else { last_seen(x.status.as_ref()) };
                if let Some(p) = &x.phone { rows.push((format!("+{p}"), "Mobile".into())); }
                if let Some(n) = &x.username { rows.push((format!("@{n}"), "Username".into())); }
            }
            if let Some(pref) = pref {
                if let Ok(tl::enums::users::UserFull::Full(full)) = client.invoke(&tl::functions::users::GetFullUser { id: pref.into() }).await {
                    let tl::enums::UserFull::Full(f) = full.full_user;
                    if let Some(about) = f.about.filter(|a| !a.is_empty()) { rows.push((about, if status == "bot" { "About".into() } else { "Bio".into() })); }
                }
            }
            ProfileInfo { status, rows, open: pref.map(|p| (key, name, p)), is_user: true }
        }
        _ => {
            let broadcast = matches!(peer, Peer::Channel(_));
            let mut status = if broadcast { "channel".to_string() } else { "group".to_string() };
            if let Some(u) = peer.username() { rows.push((format!("t.me/{u}"), "Link".into())); }
            if let (Some(pref), false) = (pref, matches!(peer, Peer::Group(g) if matches!(g.raw, tl::enums::Chat::Chat(_)))) {
                if let Ok(tl::enums::messages::ChatFull::Full(full)) = client.invoke(&tl::functions::channels::GetFullChannel { channel: pref.into() }).await {
                    if let tl::enums::ChatFull::ChannelFull(cf) = full.full_chat {
                        if let Some(n) = cf.participants_count {
                            status = format!("{n} {}", if broadcast { "subscribers" } else { "members" });
                            if let Some(o) = cf.online_count.filter(|o| *o > 0 && !broadcast) { status.push_str(&format!(", {o} online")); }
                        }
                        if !cf.about.is_empty() { rows.push((cf.about, "Info".into())); }
                    }
                }
            }
            ProfileInfo { status, rows, open: pref.map(|p| (key, name, p)), is_user: false }
        }
    }
}

fn doc_ext(d: &Document) -> String {
    if let Some(e) = d.name().and_then(|n| n.rsplit_once('.')).map(|x| x.1.to_lowercase()) { return e; }
    match d.mime_type().unwrap_or("") {
        "video/mp4" => "mp4", "video/webm" => "webm", "video/quicktime" => "mov", "image/webp" => "webp",
        "image/png" => "png", "image/jpeg" => "jpg", "image/gif" => "gif", _ => "bin",
    }.into()
}

/// which profile photo someone has right now (changes when they set a new one)
fn photo_id(p: &Peer) -> Option<i64> {
    match p {
        Peer::User(u) => u.photo().map(|x| x.photo_id),
        Peer::Group(g) => g.photo().map(|x| x.photo_id),
        Peer::Channel(c) => c.photo().map(|x| x.photo_id),
        Peer::Community(c) => c.photo().map(|x| x.photo_id),
    }
}

fn cache_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/telegram-tui")
}

// "+hash" invite or "@username" public chat → card info
async fn invite_info(client: &Client, code: &str) -> Result<Option<Option<InvInfo>>, InvocationError> {
    if let Some(hash) = code.strip_prefix('+') {
        let r = client.invoke(&tl::functions::messages::CheckChatInvite { hash: hash.to_string() }).await;
        return Ok(Some(match r {
            Ok(tl::enums::ChatInvite::Invite(ci)) => Some(InvInfo {
                name: ci.title, members: Some(ci.participants_count.max(0) as u64), online: None, id: None,
                kind: if ci.broadcast { "CHANNEL".into() } else { "GROUP".into() },
            }),
            Ok(tl::enums::ChatInvite::Already(a)) => {
                let p = Peer::from_raw(client, a.chat);
                Some(InvInfo { name: p.name().unwrap_or("?").into(), members: None, online: None, id: Some(chat_key(p.id())), kind: peer_kind(&p).1.into() })
            }
            Ok(tl::enums::ChatInvite::Peek(a)) => {
                let p = Peer::from_raw(client, a.chat);
                Some(InvInfo { name: p.name().unwrap_or("?").into(), members: None, online: None, id: None, kind: peer_kind(&p).1.into() })
            }
            Err(_) => None,
        }));
    }
    let name = code.trim_start_matches('@');
    let Some(peer) = client.resolve_username(name).await? else { return Ok(Some(None)) };
    if matches!(peer, Peer::User(_)) { return Ok(None); }
    let (_, kind) = peer_kind(&peer);
    let (mut members, mut online) = (None, None);
    if let Ok(Some(pref)) = peer.to_ref().await {
        if let Ok(tl::enums::messages::ChatFull::Full(full)) = client.invoke(&tl::functions::channels::GetFullChannel { channel: pref.into() }).await {
            if let tl::enums::ChatFull::ChannelFull(cf) = full.full_chat {
                members = cf.participants_count.map(|n| n.max(0) as u64);
                online = cf.online_count.map(|n| n.max(0) as u64);
            }
        }
    }
    Ok(Some(Some(InvInfo { name: peer.name().unwrap_or("?").into(), members, online, id: Some(chat_key(peer.id())), kind: kind.into() })))
}

async fn join(client: &Client, code: &str) -> Result<(String, Option<String>), InvocationError> {
    if let Some(hash) = code.strip_prefix('+') {
        let info = invite_info(client, code).await.ok().flatten().flatten();
        match client.invoke(&tl::functions::messages::ImportChatInvite { hash: hash.to_string() }).await {
            Ok(_) => {}
            Err(e) if e.to_string().contains("USER_ALREADY_PARTICIPANT") => {}
            Err(e) => return Err(e),
        }
        return Ok((info.map(|i| i.name).unwrap_or_default(), None));
    }
    let name = code.trim_start_matches('@');
    let peer = client.resolve_username(name).await?.ok_or_else(|| InvocationError::Io(io::Error::other("no such group or channel")))?;
    let pref = peer.to_ref().await.ok().flatten().ok_or_else(|| InvocationError::Io(io::Error::other("can't join that")))?;
    client.join_chat(pref).await?;
    Ok((peer.name().unwrap_or("?").to_string(), Some(chat_key(peer.id()))))
}

pub async fn run(client: Client, mut rx: UnboundedReceiver<Cmd>, tx: UnboundedSender<Ev>) {
    if let Ok(me) = client.get_me().await {
        let name = me.full_name();
        let _ = ME.set(if name.trim().is_empty() { "You".into() } else { name });
        let _ = ME_PEER.set(Peer::User(me));
    }
    match load_dialogs(&client).await {
        Ok(d) => { let _ = tx.send(Ev::Dialogs(d)); }
        Err(e) => { let _ = tx.send(Ev::Error(format!("couldn't load chats: {e}"))); }
    }
    while let Some(cmd) = rx.recv().await {
        let (client, tx) = (client.clone(), tx.clone());
        tokio::spawn(async move {
            let res: Result<(), InvocationError> = async {
                match cmd {
                    Cmd::Dialogs => { let d = load_dialogs(&client).await?; let _ = tx.send(Ev::Dialogs(d)); }
                    Cmd::Fetch(key, pref) => { let v = history(&client, pref, None).await?; let _ = tx.send(Ev::Messages(key, v)); }
                    Cmd::FetchBefore(key, pref, id) => { let v = history(&client, pref, Some(id)).await?; let _ = tx.send(Ev::Older(key, v)); }
                    Cmd::MarkRead(pref) => { client.mark_as_read(pref).await?; }
                    Cmd::Edit(key, pref, id, text) => {
                        client.edit_message(pref, id, InputMessage::new().text(text)).await?;
                        let _ = key;
                    }
                    Cmd::React(pref, id, emoji) => {
                        let r = match emoji { Some(e) => grammers_client::message::InputReactions::emoticon(e), None => grammers_client::message::InputReactions::remove() };
                        client.send_reactions(pref, id, r).await?;
                    }
                    Cmd::Presence(key, pref) => {
                        for u in client.invoke(&tl::functions::users::GetUsers { id: vec![pref.into()] }).await? {
                            if let tl::enums::User::User(x) = u {
                                let st = if x.bot { "bot".to_string() } else if x.is_self { String::new() } else { last_seen(x.status.as_ref()) };
                                let _ = tx.send(Ev::Presence(key.clone(), st));
                            }
                        }
                    }
                    Cmd::Typing(pref) => {
                        client.invoke(&tl::functions::messages::SetTyping { peer: pref.into(), top_msg_id: None, action: tl::enums::SendMessageAction::SendMessageTypingAction }).await?;
                    }
                    Cmd::Delete(key, pref, id) => {
                        client.delete_messages(pref, &[id]).await?;
                        let _ = tx.send(Ev::Deleted(Some(key), vec![id.to_string()]));
                        let _ = tx.send(Ev::Status("message deleted".into()));
                    }
                    Cmd::DeleteChat(key, pref, revoke) => {
                        let hist = |revoke| tl::functions::messages::DeleteHistory { just_clear: false, revoke, peer: pref.into(), max_id: 0, min_date: None, max_date: None };
                        match pref.id.kind() {
                            PeerKind::User => { client.invoke(&hist(revoke)).await?; }
                            PeerKind::Chat => {
                                // leave, then clear it from our side (like Telegram's "Delete and leave")
                                client.delete_dialog(pref).await?;
                                let _ = client.invoke(&hist(false)).await;
                            }
                            _ => client.delete_dialog(pref).await?,
                        }
                        let _ = tx.send(Ev::ChatGone(key));
                    }
                    Cmd::Send(key, pref, text, attach, reply) => {
                        let mut msg = InputMessage::new().text(text).reply_to(reply);
                        if let Some(a) = attach {
                            let _ = tx.send(Ev::Status(format!("uploading {}…", a.name)));
                            let len = a.data.len();
                            let up = client.upload_stream(&mut io::Cursor::new(a.data), len, a.name.clone()).await
                                .map_err(|e| InvocationError::Io(e))?;
                            msg = if matches!(a.mime.as_str(), "image/png" | "image/jpeg") { msg.photo(up) } else { msg.document(up).mime_type(&a.mime) };
                        }
                        let sent = client.send_message(pref, msg).await?;
                        let _ = tx.send(Ev::New(key, convert(&sent), true));
                    }
                    Cmd::Img(src, dl) => {
                        let bytes = download(&client, &dl).await.ok();
                        let img = match bytes {
                            Some(b) => tokio::task::spawn_blocking(move || image::load_from_memory(&b).ok()).await.ok().flatten(),
                            None => None,
                        };
                        let _ = tx.send(Ev::Img(src, img));
                    }
                    Cmd::Me => { if let Some(me) = me_info(&client).await { let _ = tx.send(Ev::Me(me)); } }
                    Cmd::SaveName(first, last) => {
                        client.invoke(&tl::functions::account::UpdateProfile { first_name: Some(first), last_name: Some(last), about: None }).await?;
                        let _ = tx.send(Ev::Status("name saved".into()));
                        if let Some(me) = me_info(&client).await { let _ = tx.send(Ev::Me(me)); }
                    }
                    Cmd::SaveBio(bio) => {
                        client.invoke(&tl::functions::account::UpdateProfile { first_name: None, last_name: None, about: Some(bio) }).await?;
                        let _ = tx.send(Ev::Status("bio saved".into()));
                        if let Some(me) = me_info(&client).await { let _ = tx.send(Ev::Me(me)); }
                    }
                    Cmd::SetPhoto(jpeg) => {
                        let _ = tx.send(Ev::SettingsMsg("uploading profile photo…".into()));
                        let len = jpeg.len();
                        let up = client.upload_stream(&mut io::Cursor::new(jpeg), len, "photo.jpg".into()).await
                            .map_err(|e| InvocationError::Io(e))?;
                        client.invoke(&tl::functions::photos::UploadProfilePhoto {
                            fallback: false, bot: None, file: Some(up.raw), video: None, video_start_ts: None, video_emoji_markup: None,
                        }).await?;
                        let _ = tx.send(Ev::SettingsMsg("profile photo updated".into()));
                        // fresh "me" (new photo id), then replace our picture everywhere (small + big) and in the disk cache
                        if let Some(me) = me_info(&client).await {
                            let peer = me.peer.clone();
                            let small = me.key.clone();
                            let big = small.replacen("av:", "avbig:", 1);
                            let _ = tx.send(Ev::Me(me));
                            for (key, is_big) in [(small, false), (big, true)] {
                                if let Ok(Some(photo)) = peer.photo(is_big).await {
                                    let mut it = client.iter_download(&photo);
                                    let mut bytes = vec![];
                                    while let Ok(Some(c)) = it.next().await { bytes.extend(c); }
                                    if let Some(img) = tokio::task::spawn_blocking(move || image::load_from_memory(&bytes).ok().map(round)).await.ok().flatten() {
                                        let dir = cache_dir().join("avatars");
                                        let file = dir.join(format!("{}.png", key.replace([':', '/'], "_")));
                                        let _ = std::fs::create_dir_all(&dir);
                                        if img.save(&file).is_ok() { let _ = std::fs::write(file.with_extension("id"), photo_id(&peer).map(|i| i.to_string()).unwrap_or_default()); }
                                        let _ = tx.send(Ev::Img(key, Some(img)));
                                    }
                                }
                            }
                        }
                    }
                    Cmd::SaveUsername(u) => {
                        client.invoke(&tl::functions::account::UpdateUsername { username: u }).await?;
                        let _ = tx.send(Ev::Status("username saved".into()));
                        if let Some(me) = me_info(&client).await { let _ = tx.send(Ev::Me(me)); }
                    }
                    Cmd::GetPrivacy => {
                        let mut out = [0u8; 2];
                        for (i, key) in [tl::enums::InputPrivacyKey::StatusTimestamp, tl::enums::InputPrivacyKey::ProfilePhoto].into_iter().enumerate() {
                            let r: tl::types::account::PrivacyRules = client.invoke(&tl::functions::account::GetPrivacy { key }).await?.into();
                            out[i] = privacy_level(&r.rules);
                        }
                        let _ = tx.send(Ev::Privacy(out));
                    }
                    Cmd::SetPrivacy(which, level) => {
                        let key = if which == 0 { tl::enums::InputPrivacyKey::StatusTimestamp } else { tl::enums::InputPrivacyKey::ProfilePhoto };
                        let rule = match level {
                            0 => tl::enums::InputPrivacyRule::InputPrivacyValueAllowAll,
                            1 => tl::enums::InputPrivacyRule::InputPrivacyValueAllowContacts,
                            _ => tl::enums::InputPrivacyRule::InputPrivacyValueDisallowAll,
                        };
                        client.invoke(&tl::functions::account::SetPrivacy { key, rules: vec![rule] }).await?;
                        let _ = tx.send(Ev::Status("privacy saved".into()));
                    }
                    Cmd::Sessions => {
                        let r: tl::types::account::Authorizations = client.invoke(&tl::functions::account::GetAuthorizations {}).await?.into();
                        let mut list: Vec<SessionInfo> = r.authorizations.into_iter().map(|a| {
                            let a: tl::types::Authorization = a.into();
                            SessionInfo {
                                hash: a.hash, current: a.current,
                                device: format!("{} {}", a.device_model, a.system_version).trim().to_string(),
                                app: format!("{} {}", a.app_name, a.app_version).trim().to_string(),
                                place: [a.region, a.country].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", "),
                                active: if a.current { "online".into() } else { fmt_time(a.date_active as i64) },
                            }
                        }).collect();
                        list.sort_by_key(|s| !s.current);
                        let _ = tx.send(Ev::Sessions(list));
                    }
                    Cmd::EndSession(hash) => {
                        client.invoke(&tl::functions::account::ResetAuthorization { hash }).await?;
                        let _ = tx.send(Ev::Status("session ended".into()));
                    }
                    Cmd::LogOut => {
                        client.sign_out().await?;
                        let _ = tx.send(Ev::LoggedOut);
                    }
                    Cmd::Profile(key, peer) => {
                        let info = profile(&client, &peer).await;
                        let _ = tx.send(Ev::Profile(key, info));
                    }
                    Cmd::Avatar(key, peer) | Cmd::BigAvatar(key, peer) => {
                        let big = key.starts_with("avbig:");
                        // 1. what we saved last time shows up right away
                        let dir = cache_dir().join("avatars");
                        let file = dir.join(format!("{}.png", key.replace([':', '/'], "_")));
                        let idf = file.with_extension("id");
                        let saved_id = std::fs::read_to_string(&idf).ok().and_then(|t| t.trim().parse::<i64>().ok());
                        let mut have = false;
                        if file.exists() {
                            let f = file.clone();
                            if let Some(img) = tokio::task::spawn_blocking(move || image::open(f).ok()).await.ok().flatten() {
                                let _ = tx.send(Ev::Img(key.clone(), Some(img)));
                                have = true;
                            }
                        }
                        // 2. only download if their photo is different now (or we can't tell and have nothing)
                        let current = photo_id(&peer);
                        if have && (current.is_none() || current == saved_id) { return Ok(()); }
                        match peer.photo(big).await {
                            Ok(None) if have => {}
                            Ok(None) => { let _ = tx.send(Ev::Img(key, None)); } // really has no photo
                            Ok(Some(photo)) => {
                                let mut it = client.iter_download(&photo);
                                let mut bytes = vec![];
                                let mut ok = true;
                                loop {
                                    match it.next().await { Ok(Some(c)) => bytes.extend(c), Ok(None) => break, Err(_) => { ok = false; break; } }
                                }
                                let img = if ok { tokio::task::spawn_blocking(move || image::load_from_memory(&bytes).ok().map(round)).await.ok().flatten() } else { None };
                                match img {
                                    Some(img) => {
                                        let _ = std::fs::create_dir_all(&dir);
                                        if img.save(&file).is_ok() { let _ = std::fs::write(&idf, current.map(|i| i.to_string()).unwrap_or_default()); }
                                        let _ = tx.send(Ev::Img(key, Some(img)));
                                    }
                                    None if have => {}
                                    None => { let _ = tx.send(Ev::ImgFailed(key)); }
                                }
                            }
                            Err(_) if have => {}
                            Err(_) => { let _ = tx.send(Ev::ImgFailed(key)); }
                        }
                    }
                    Cmd::OpenImg(src, dl) => {
                        let ext = match &dl { Dl::Doc(d) => doc_ext(d), _ => "jpg".into() };
                        let dir = cache_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        let path = dir.join(format!("{}.{ext}", src.replace([':', '/'], "_")));
                        if !path.exists() {
                            let b = download(&client, &dl).await?;
                            std::fs::write(&path, b).map_err(InvocationError::Io)?;
                        }
                        let player = if std::process::Command::new("sh").args(["-c", "command -v mpv"]).output().is_ok_and(|o| o.status.success()) { "mpv" } else { "xdg-open" };
                        let _ = std::process::Command::new(player).arg(&path)
                            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
                        let _ = tx.send(Ev::Status("opened image".into()));
                    }
                    Cmd::Video(src, dl) => {
                        let tgs = matches!(&dl, Dl::Doc(d) if d.mime_type() == Some("application/x-tgsticker"));
                        let ext = match &dl { _ if tgs => "tgs".into(), Dl::Doc(d) => doc_ext(d), _ => "mp4".into() };
                        let dir = cache_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        let path = dir.join(format!("{}.{ext}", src.replace([':', '/'], "_")));
                        if !path.exists() {
                            // parallel download straight to disk; temp name so a half file is never played
                            let tmp = path.with_extension("part");
                            let r = match &dl {
                                Dl::Doc(d) => client.download_media(d, &tmp).await,
                                Dl::Photo(p) => client.download_media(p, &tmp).await,
                                Dl::Thumb(t) => client.download_media(t, &tmp).await,
                            };
                            if r.is_err() || std::fs::rename(&tmp, &path).is_err() {
                                let _ = std::fs::remove_file(&tmp);
                                let _ = tx.send(Ev::VideoFailed(src));
                                return Ok(());
                            }
                        }
                        let _ = tx.send(Ev::VideoReady(src, path));
                    }
                    Cmd::InviteInfo(code) => {
                        let info = invite_info(&client, &code).await.unwrap_or(Some(None));
                        let _ = tx.send(Ev::Invite(code, info));
                    }
                    Cmd::Join(code) => {
                        let (name, id) = join(&client, &code).await?;
                        let _ = tx.send(Ev::Joined(name, id));
                        tokio::time::sleep(Duration::from_millis(700)).await;
                        let d = load_dialogs(&client).await?;
                        let _ = tx.send(Ev::Dialogs(d));
                    }
                }
                Ok(())
            }.await;
            if let Err(e) = res { let _ = tx.send(Ev::Error(err_text(&e))); }
        });
    }
}

pub async fn updates(mut stream: grammers_client::client::UpdateStream, tx: UnboundedSender<Ev>, calls: UnboundedSender<crate::calls::CallIn>) {
    loop {
        match stream.next().await {
            Ok(Update::NewMessage(m)) => { let _ = tx.send(Ev::New(chat_key(m.peer_id()), convert(&m), m.outgoing())); }
            Ok(Update::MessageEdited(m)) => { let _ = tx.send(Ev::Edited(chat_key(m.peer_id()), convert(&m))); }
            Ok(Update::MessageDeleted(d)) => {
                let ch = d.channel_id().map(|c| chat_key(PeerId::channel_unchecked(c)));
                let _ = tx.send(Ev::Deleted(ch, d.messages().iter().map(|i| i.to_string()).collect()));
            }
            Ok(Update::Raw(raw)) => {
                use tl::enums::Update as U;
                let typing = |a: &tl::enums::SendMessageAction| !matches!(a, tl::enums::SendMessageAction::SendMessageCancelAction);
                let ev = match raw.raw {
                    U::PhoneCall(x) => { crate::calls::log("raw update: phoneCall"); let _ = calls.send(crate::calls::CallIn::Phone(x.phone_call)); None }
                    U::PhoneCallSignalingData(x) => { let _ = calls.send(crate::calls::CallIn::Signal(x.phone_call_id, x.data)); None }
                    U::UserStatus(x) => Some(Ev::Presence(chat_key(PeerId::user_unchecked(x.user_id)), last_seen(Some(&x.status)))),
                    U::UserTyping(x) => { let k = chat_key(PeerId::user_unchecked(x.user_id)); Some(Ev::Typing(k.clone(), k, typing(&x.action))) }
                    U::ChatUserTyping(x) => Some(Ev::Typing(chat_key(PeerId::chat_unchecked(x.chat_id)), chat_key(PeerId::from(x.from_id)), typing(&x.action))),
                    U::ChannelUserTyping(x) => Some(Ev::Typing(chat_key(PeerId::channel_unchecked(x.channel_id)), chat_key(PeerId::from(x.from_id)), typing(&x.action))),
                    U::ReadHistoryOutbox(x) => Some(Ev::ReadOut(chat_key(PeerId::from(x.peer)), x.max_id)),
                    U::ReadChannelOutbox(x) => Some(Ev::ReadOut(chat_key(PeerId::channel_unchecked(x.channel_id)), x.max_id)),
                    U::MessageReactions(x) => Some(Ev::Reactions(chat_key(PeerId::from(x.peer)), x.msg_id.to_string(), reactions_of(&x.reactions))),
                    _ => None,
                };
                if let Some(ev) = ev { let _ = tx.send(ev); }
            }
            Ok(_) => {}
            Err(e) => {
                let _ = tx.send(Ev::Status(format!("connection problem: {e} — retrying")));
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}
