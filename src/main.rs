// telegram-tui: small black & white Telegram client for the terminal (2026-11-27).
// Same look and keys as discord-tui, but on Telegram's official API (MTProto via grammers),
// which allows third-party clients. Login: phone + code (+ 2FA password) on first run.
// Config: ~/.config/telegram-tui/{api,session.sqlite}. Cache: ~/.cache/telegram-tui.
mod backend;
mod tgs;
mod calls;
use calls::{CallIn, CallState, CallUi};

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use backend::{Attach, ChatInfo, Cmd, Dl, Ev, Img, InvInfo, MeInfo, Msg, PAGE, ProfileInfo, SessionInfo, Voice};
use std::sync::Mutex;
use grammers_client::peer::Peer;
use grammers_client::{Client, SenderPool, SignInError, sender::UpdatesConfiguration, session::{storages::SqliteSession, types::PeerRef}};
use ratatui::{
    crossterm::{
        event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
        execute,
    },
    prelude::*,
    widgets::{Block, Paragraph},
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use image::DynamicImage;
use ratatui_image::{Image, Resize, picker::Picker, protocol::Protocol};

const SIDEBAR: u16 = 28;
const IMG_MAX_COLS: usize = 50;
const IMG_MAX_ROWS: usize = 15;

enum Inv { Loading, Bad, Skip, Ok { name: String, members: Option<u64>, online: Option<u64>, gid: String, kind: String } }

struct Popup { entering: bool, text: String, code: String, sel: usize, msg: String, rect: Rect }

// ───────────────────────────── video ─────────────────────────────

/// muted inline playback: ffmpeg decodes the cached file in a loop at 12 fps into raw RGB frames
struct Player {
    frame: Arc<Mutex<(u64, Option<DynamicImage>)>>,
    /// the latest frame already encoded for the full box (made in the background thread)
    full: Arc<Mutex<Option<Protocol>>>,
    child: Option<std::process::Child>,
    seen: (u64, u16, u16),
    proto: Option<Protocol>,
}

/// a short animation (sticker) rendered like Telegram does: every frame once, at the size it's
/// shown, already encoded for the terminal; playback just picks the frame for the current time
struct Anim {
    frames: Arc<Mutex<Vec<Protocol>>>,
    fps: Arc<Mutex<f64>>,
    ready: Arc<std::sync::atomic::AtomicBool>,
    t0: std::time::Instant,
}

impl Anim {
    fn start(path: PathBuf, picker: Picker, c: u16, r: u16, w: u32, h: u32) -> Anim {
        let frames = Arc::new(Mutex::new(vec![]));
        let fps = Arc::new(Mutex::new(30.0));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (fr, fp, rd) = (Arc::clone(&frames), Arc::clone(&fps), Arc::clone(&ready));
        std::thread::spawn(move || {
            let decoded = if path.extension().is_some_and(|e| e == "tgs") {
                fs::read(&path).ok().and_then(|b| tgs::render_frames(&b, w, h, 30.0).ok())
            } else {
                decode_all(&path, w, h)
            };
            if let Some((imgs, rate)) = decoded {
                let mut done = vec![];
                for img in imgs {
                    if let Ok(p) = picker.new_protocol(img, Size::new(c, r), Resize::Fit(None)) { done.push(p); }
                }
                if let Ok(mut f) = fr.lock() { *f = done; }
                if let Ok(mut f) = fp.lock() { *f = rate; }
            }
            rd.store(true, std::sync::atomic::Ordering::Release);
        });
        Anim { frames, fps, ready, t0: std::time::Instant::now() }
    }
}

fn ffmpeg_bin() -> Option<String> {
    ["ffmpeg".to_string(), format!("{}/.local/bin/ffmpeg", std::env::var("HOME").unwrap_or_default())]
        .into_iter().find(|p| std::process::Command::new(p).arg("-version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success()))
}

/// every frame of a short clip (video sticker), keeping transparency → black (libvpx keeps webm alpha)
fn decode_all(path: &std::path::Path, w: u32, h: u32) -> Option<(Vec<DynamicImage>, f64)> {
    use std::io::Read;
    let webm = path.extension().is_some_and(|e| e == "webm");
    let mut cmd = std::process::Command::new(ffmpeg_bin()?);
    cmd.args(["-loglevel", "error", "-nostdin"]);
    if webm { cmd.args(["-c:v", "libvpx-vp9"]); }
    let out = cmd.arg("-i").arg(path)
        .args(["-an", "-vf", &format!("fps=30,scale={w}:{h}:flags=bilinear"), "-frames:v", "300", "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
    let n = (w * h * 4) as usize;
    let mut frames = vec![];
    let mut rd = &out.stdout[..];
    let mut buf = vec![0u8; n];
    while rd.read_exact(&mut buf).is_ok() {
        let mut rgb = image::RgbImage::new(w, h);
        for (i, px) in buf.chunks_exact(4).enumerate() {
            let a = px[3] as u32;
            rgb.put_pixel(i as u32 % w, i as u32 / w, image::Rgb([(px[0] as u32 * a / 255) as u8, (px[1] as u32 * a / 255) as u8, (px[2] as u32 * a / 255) as u8]));
        }
        frames.push(DynamicImage::ImageRgb8(rgb));
    }
    (!frames.is_empty()).then_some((frames, 30.0))
}

impl Player {
    fn start(path: &std::path::Path, w: u32, h: u32, enc: Option<(Picker, u16, u16)>) -> Option<Player> {
        let ffmpeg = ["ffmpeg", &format!("{}/.local/bin/ffmpeg", std::env::var("HOME").unwrap_or_default())]
            .into_iter().find(|p| std::process::Command::new(p).arg("-version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success()))?
            .to_string();
        let mut child = std::process::Command::new(ffmpeg)
            .args(["-loglevel", "error", "-nostdin", "-stream_loop", "-1", "-re", "-i"]).arg(path)
            .args(["-an", "-vf", &format!("fps=12,scale={w}:{h}:flags=bilinear"), "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
            .spawn().ok()?;
        let mut out = child.stdout.take()?;
        let frame = Arc::new(Mutex::new((0u64, None)));
        let full = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&frame);
        let shared_full = Arc::clone(&full);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = vec![0u8; (w * h * 3) as usize];
            let mut n = 0u64;
            while out.read_exact(&mut buf).is_ok() {
                n += 1;
                if let Some(img) = image::RgbImage::from_raw(w, h, buf.clone()) {
                    let img = DynamicImage::ImageRgb8(img);
                    // encode here, not on the UI thread
                    if let Some((p, c, r)) = &enc {
                        if let Ok(pr) = p.new_protocol(img.clone(), Size::new(*c, *r), Resize::Fit(None)) {
                            if let Ok(mut f) = shared_full.lock() { *f = Some(pr); }
                        }
                    }
                    if let Ok(mut f) = shared.lock() { *f = (n, Some(img)); }
                }
            }
        });
        Some(Player { frame, full, child: Some(child), seen: (0, 0, 0), proto: None })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() { let _ = c.kill(); let _ = c.wait(); }
    }
}

// ───────────────────────────── settings ─────────────────────────────

/// client-side preferences, saved in ~/.config/telegram-tui/settings
#[derive(Clone)]
struct Prefs { notify: bool, notify_groups: bool, preview: bool, images: bool, avatars: bool, autoplay: bool }

impl Prefs {
    fn path() -> PathBuf { config_dir().join("settings") }
    fn load() -> Self {
        let mut p = Prefs { notify: true, notify_groups: false, preview: true, images: true, avatars: true, autoplay: true };
        for line in fs::read_to_string(Self::path()).unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim() == "1";
            match k.trim() {
                "notify" => p.notify = v, "notify_groups" => p.notify_groups = v, "preview" => p.preview = v,
                "images" => p.images = v, "avatars" => p.avatars = v, "autoplay" => p.autoplay = v, _ => {}
            }
        }
        p
    }
    fn save(&self) {
        let b = |x: bool| if x { 1 } else { 0 };
        let _ = fs::write(Self::path(), format!("notify={}\nnotify_groups={}\npreview={}\nimages={}\navatars={}\nautoplay={}\n",
            b(self.notify), b(self.notify_groups), b(self.preview), b(self.images), b(self.avatars), b(self.autoplay)));
    }
    fn toggle(&mut self, i: u8) {
        match i { 0 => self.notify ^= true, 1 => self.notify_groups ^= true, 2 => self.preview ^= true, 3 => self.images ^= true, 4 => self.avatars ^= true, _ => self.autoplay ^= true }
        self.save();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page { Main, Account, Notify, Privacy, Sessions, Chat, Advanced, LogOut }

#[derive(Clone)]
enum Act { Nav(Page), Toggle(u8), Edit(u8), Cycle(u8), EndSession(i64), Clear, LogOut, Info, Photo }

struct Item { label: String, value: String, act: Act }

struct SettingsUi { page: Page, sel: usize, edit: Option<(u8, String)>, msg: String, rect: Rect, hits: Vec<(Rect, usize)>, confirm: Option<i64> }

const PRIVACY: [&str; 3] = ["Everybody", "My Contacts", "Nobody"];

/// right-click menu on a message (or on a chat in the sidebar: `msg` is then the chat id)
struct Menu { x: u16, y: u16, msg: String, sel: usize, confirm: bool, rect: Rect, items: Vec<MItem> }

#[derive(Clone, PartialEq)]
enum MItem { Reply, Edit, React, Copy, Delete, Emoji(&'static str), DeleteChat, DeleteBoth, Leave(&'static str) }

const REACTIONS: [&str; 7] = ["👍", "❤️", "😂", "😮", "😢", "🔥", "👎"];

/// a voice message playing (ffmpeg decodes → aplay); dropping it stops the sound
struct VoicePlay { src: String, started: std::time::Instant, dur: f64, kids: Vec<std::process::Child> }

impl Drop for VoicePlay {
    fn drop(&mut self) { for k in self.kids.iter_mut() { let _ = k.kill(); let _ = k.wait(); } }
}

impl VoicePlay {
    fn start(src: &str, path: &std::path::Path, dur: f64) -> Option<VoicePlay> {
        let mut dec = std::process::Command::new(ffmpeg_bin()?)
            .args(["-loglevel", "error", "-nostdin", "-i"]).arg(path)
            .args(["-f", "s16le", "-ac", "2", "-ar", "48000", "-"])
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
            .spawn().ok()?;
        let pcm = dec.stdout.take()?;
        let play = std::process::Command::new("aplay").args(["-q", "-f", "S16_LE", "-r", "48000", "-c", "2", "-"])
            .stdin(std::process::Stdio::from(pcm)).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .spawn().ok()?;
        Some(VoicePlay { src: src.to_string(), started: std::time::Instant::now(), dur, kids: vec![dec, play] })
    }
    fn done(&self) -> bool { self.dur > 0.0 && self.started.elapsed().as_secs_f64() > self.dur + 0.5 }
}

/// a call sound: plays once, or loops until dropped (ringing)
struct Sound { stop: Arc<std::sync::atomic::AtomicBool> }

impl Sound {
    fn file(name: &str) -> PathBuf {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(format!(".local/share/telegram-tui/sounds/{name}.mp3"))
    }
    fn play(name: &str, looped: bool) -> Option<Sound> {
        let path = Self::file(name);
        if !path.exists() { return None; }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let st = Arc::clone(&stop);
        std::thread::spawn(move || loop {
            let Some(mut v) = VoicePlay::start("sound", &path, 0.0) else { return };
            // wait for this round to finish (aplay exits) or for a stop
            loop {
                if st.load(std::sync::atomic::Ordering::Relaxed) { return; } // dropping v kills ffmpeg + aplay
                if v.kids.last_mut().and_then(|k| k.try_wait().ok()).flatten().is_some() { break; }
                std::thread::sleep(Duration::from_millis(40));
            }
            drop(v);
            if !looped || st.load(std::sync::atomic::Ordering::Relaxed) { return; }
            std::thread::sleep(Duration::from_millis(300));
        });
        Some(Sound { stop })
    }
}

impl Drop for Sound {
    fn drop(&mut self) { self.stop.store(true, std::sync::atomic::Ordering::Relaxed); }
}

/// Telegram Desktop's call icons (white symbol on black, ~/.local/share/telegram-tui/icons), drawn
/// on black: inside a colored circle (call panel buttons) or bare (top-right controls)
fn icon_image(name: &str, circle: Option<[u8; 3]>, tint: [u8; 3], px: u32) -> Option<DynamicImage> {
    let path = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(format!(".local/share/telegram-tui/icons/{name}.png"));
    let icon = image::open(path).ok()?.to_rgba8();
    let mut out = image::RgbImage::from_pixel(px, px, image::Rgb([0, 0, 0]));
    if let Some(c) = circle {
        let rad = px as f64 / 2.0;
        for (x, y, p) in out.enumerate_pixels_mut() {
            let d = ((x as f64 + 0.5 - rad).powi(2) + (y as f64 + 0.5 - rad).powi(2)).sqrt();
            let a = (rad - d).clamp(0.0, 1.0);
            for k in 0..3 { p.0[k] = (c[k] as f64 * a) as u8; }
        }
    }
    // Telegram's files have lots of empty space around the symbol: cut it away first, so the
    // symbol itself fills the box (otherwise a 1-row icon is just a few pixels)
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for (x, y, p) in icon.enumerate_pixels() {
        if p.0[0].max(p.0[1]).max(p.0[2]) > 24 && p.0[3] > 24 { x0 = x0.min(x); y0 = y0.min(y); x1 = x1.max(x); y1 = y1.max(y); }
    }
    let icon = if x1 >= x0 && y1 >= y0 { image::imageops::crop_imm(&icon, x0, y0, x1 - x0 + 1, y1 - y0 + 1).to_image() } else { icon };
    let room = if circle.is_some() { px * 46 / 100 } else { px * 92 / 100 };
    let sc = room as f64 / icon.width().max(icon.height()) as f64;
    let (iw, ih) = (((icon.width() as f64 * sc).round() as u32).max(1), ((icon.height() as f64 * sc).round() as u32).max(1));
    let ic = image::imageops::resize(&icon, iw, ih, image::imageops::FilterType::Lanczos3);
    let (offx, offy) = ((px - iw) / 2, (px - ih) / 2);
    for (x, y, p) in ic.enumerate_pixels() {
        // Telegram's icon files are a white symbol on solid black: brightness is the shape
        let a = (p.0[0].max(p.0[1]).max(p.0[2]) as f64 / 255.0) * (p.0[3] as f64 / 255.0);
        if a == 0.0 { continue; }
        let o = out.get_pixel_mut(x + offx, y + offy);
        for k in 0..3 { o.0[k] = (o.0[k] as f64 * (1.0 - a) + tint[k] as f64 * a) as u8; }
    }
    Some(DynamicImage::ImageRgb8(out))
}

const GREY_BTN: [u8; 3] = [72, 74, 78];
const WHITE: [u8; 3] = [255, 255, 255];
const DARK: [u8; 3] = [28, 28, 30];
const RED: [u8; 3] = [240, 78, 78];
const GREEN: [u8; 3] = [76, 196, 94];
const DIM: [u8; 3] = [150, 150, 150];

fn clock(secs: f64) -> String { let s = secs.max(0.0) as u64; format!("{}:{:02}", s / 60, s % 60) }

/// person/group info popup (click a picture or name)
struct Profile { key: String, name: String, seed: i64, info: Option<ProfileInfo>, sel: usize, rect: Rect, hits: Vec<(Rect, usize)> }

// ───────────────────────────── model ─────────────────────────────

struct Chan { id: String, name: String, pref: PeerRef }
struct Guild { id: String, name: String, chans: Vec<Chan>, open: bool }

#[derive(Clone, Copy)]
enum Row { DmHeader, Dm(usize), Guild(usize), Chan(usize, usize), Join, Settings }

fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = vec![];
    for para in text.replace('\t', "    ").replace('\r', "").split('\n') {
        let (mut line, mut lw) = (String::new(), 0usize);
        for word in para.split(' ') {
            let ww = word.width();
            if lw > 0 && lw + 1 + ww > width { out.push(std::mem::take(&mut line)); lw = 0; }
            if lw > 0 { line.push(' '); lw += 1; }
            for ch in word.chars() {
                let cw = ch.width().unwrap_or(0);
                if lw + cw > width { out.push(std::mem::take(&mut line)); lw = 0; }
                line.push(ch);
                lw += cw;
            }
        }
        out.push(line);
    }
    out
}

fn counts(online: Option<u64>, members: Option<u64>) -> String {
    let mut out = vec![];
    if let Some(n) = online { out.push(format!("● {n} Online")); }
    if let Some(n) = members { out.push(format!("○ {n} Members")); }
    out.join("   ")
}

// an invite card (Discord style): 6 lines, returns (lines, button row, button x, button width)
fn invite_card(inv: Option<&Inv>, member: bool, tw: usize, ind: usize, grey: Style, bold: Style) -> (Vec<Line<'static>>, usize, u16, u16) {
    let w = if tw < 30 { tw } else { tw.min(48) };
    let iw = w.saturating_sub(4);
    let row = |content: Vec<Span<'static>>| -> Line<'static> {
        let cw: usize = content.iter().map(|s| s.content.width()).sum();
        let mut v = vec![Span::raw(" ".repeat(ind)), Span::styled("│ ", grey)];
        v.extend(content);
        v.push(Span::raw(" ".repeat(iw.saturating_sub(cw))));
        v.push(Span::styled(" │", grey));
        Line::from(v)
    };
    let edge = |l: &str, r: &str| Line::from(vec![Span::raw(" ".repeat(ind)), Span::styled(format!("{l}{}{r}", "─".repeat(w.saturating_sub(2))), grey)]);
    let (title, name, sub, button): (String, String, String, Option<(&str, Style)>) = match inv {
        Some(Inv::Skip) => return (vec![], 0, 0, 0),
        Some(Inv::Ok { name, members, online, kind, .. }) => (
            format!("YOU'VE BEEN INVITED TO JOIN A {kind}"), name.clone(), counts(*online, *members),
            Some(if member { ("  Joined  ", grey.add_modifier(Modifier::REVERSED)) } else { ("   Join   ", Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)) }),
        ),
        Some(Inv::Bad) => ("YOU RECEIVED AN INVITE, BUT…".into(), "Invalid invite".into(), "It may have expired".into(), None),
        _ => ("YOU'VE BEEN INVITED TO JOIN".into(), "loading invite…".into(), String::new(), None),
    };
    let mut lines = vec![
        edge("┌", "┐"),
        row(vec![Span::styled(trunc(&title, iw), grey)]),
        row(vec![Span::styled(trunc(&name, iw), bold)]),
        row(vec![Span::styled(trunc(&sub, iw), grey)]),
    ];
    let (bx, bw) = match button {
        Some((label, st)) => {
            let bw = label.width().min(iw);
            lines.push(row(vec![Span::raw(" ".repeat(iw - bw)), Span::styled(label.to_string(), st)]));
            ((ind + 2 + iw - bw) as u16, bw as u16)
        }
        None => { lines.push(row(vec![])); (0, 0) }
    };
    lines.push(edge("└", "┘"));
    (lines, 4, bx, bw)
}

// t.me links in a message → "+hash" (private invite) or "@name" (public group/channel), in order, no duplicates
fn find_invites(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for pat in ["t.me/", "telegram.me/", "telegram.dog/"] {
        let mut rest = text;
        while let Some(i) = rest.find(pat) {
            // must not be part of a longer host like "abt.me/"
            let ok_start = i == 0 || !rest[..i].chars().last().is_some_and(|c| c.is_ascii_alphanumeric() || c == '.');
            rest = &rest[i + pat.len()..];
            if !ok_start { continue; }
            if let Some(code) = link_code(rest) { if !out.contains(&code) { out.push(code); } }
        }
    }
    out
}

// the part after "t.me/" → code
fn link_code(path: &str) -> Option<String> {
    let seg = |p: &str| -> String { p.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect() };
    if let Some(h) = path.strip_prefix('+') { let h = seg(h); return (!h.is_empty()).then(|| format!("+{h}")); }
    if let Some(h) = path.strip_prefix("joinchat/") { let h = seg(h); return (!h.is_empty()).then(|| format!("+{h}")); }
    let name = seg(path);
    let reserved = ["s", "c", "share", "addstickers", "addemoji", "proxy", "socks", "iv", "login", "setlanguage", "addtheme", "bg", "boost", "joinchat"];
    if name.len() < 4 || reserved.contains(&name.to_lowercase().as_str()) || name.contains('-') { return None; }
    Some(format!("@{name}"))
}

// what you paste into the join popup → code
fn invite_code(t: &str) -> String {
    let t = t.trim().trim_end_matches('/');
    for pat in ["t.me/", "telegram.me/", "telegram.dog/"] {
        if let Some(i) = t.find(pat) { return link_code(&t[i + pat.len()..]).unwrap_or_default(); }
    }
    if let Some(n) = t.strip_prefix('@') { return link_code(n).unwrap_or_default(); }
    if t.starts_with('+') { return link_code(t).unwrap_or_default(); }
    link_code(t).unwrap_or_default()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) { out.push(v); i += 3; continue; }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn rule_with(w: usize, note: Option<&str>, st: Style) -> Paragraph<'static> {
    let line = match note {
        Some(n) => { let n = trunc(n, w.saturating_sub(4)); format!("──{n}{}", "─".repeat(w.saturating_sub(2 + n.width()))) }
        None => "─".repeat(w),
    };
    Paragraph::new(line).style(st)
}

// stable number for picking a placeholder color: the peer id when known, else the name
fn seed_of(key: &str, name: &str) -> i64 {
    let id = key.rsplit(':').next().unwrap_or("");
    let id = id.strip_prefix("-100").or(id.strip_prefix('-')).unwrap_or(id);
    id.parse::<i64>().unwrap_or_else(|_| name.bytes().fold(7i64, |h, b| h.wrapping_mul(31).wrapping_add(b as i64)))
}

fn initials_font() -> Option<&'static fontdue::Font> {
    static FONT: std::sync::OnceLock<Option<fontdue::Font>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        let path = std::process::Command::new("fc-match").args(["-f", "%{file}", "sans:bold"]).output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string()).filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf".into());
        let bytes = fs::read(path).ok()?;
        fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()
    }).as_ref()
}

// Telegram's placeholder: gradient circle in one of 7 colors (by id) + white initials
fn placeholder_image(seed: i64, ini: &str) -> Option<DynamicImage> {
    const COLORS: [([u8; 3], [u8; 3]); 7] = [
        ([0xFF, 0x88, 0x5E], [0xFF, 0x51, 0x6A]), // red
        ([0xFF, 0xCD, 0x6A], [0xFF, 0xA8, 0x5C]), // orange
        ([0x82, 0xB1, 0xFF], [0x66, 0x5F, 0xFF]), // violet
        ([0xA0, 0xDE, 0x7E], [0x54, 0xCB, 0x68]), // green
        ([0x53, 0xED, 0xD6], [0x28, 0xC9, 0xB7]), // cyan
        ([0x72, 0xD5, 0xFD], [0x2A, 0x9E, 0xF1]), // blue
        ([0xE0, 0xA2, 0xF3], [0xD6, 0x69, 0xED]), // pink
    ];
    let font = initials_font()?;
    let n = 160u32;
    let (top, bot) = COLORS[seed.rem_euclid(7) as usize];
    let r = n as f64 / 2.0;
    let mut img = image::RgbaImage::from_pixel(n, n, image::Rgba([0, 0, 0, 255]));
    for (x, y, p) in img.enumerate_pixels_mut() {
        let (dx, dy) = (x as f64 + 0.5 - r, y as f64 + 0.5 - r);
        let d = (dx * dx + dy * dy).sqrt();
        if d > r { continue; }
        let t = y as f64 / n as f64;
        let a = (r - d).min(1.0);
        for c in 0..3 { p.0[c] = ((top[c] as f64 * (1.0 - t) + bot[c] as f64 * t) * a) as u8; }
    }
    // initials, centered on their combined bounding box
    let px = if ini.chars().count() > 1 { 62.0 } else { 72.0 };
    let glyphs: Vec<_> = ini.chars().map(|c| font.rasterize(c, px)).collect();
    let mut pen = 0i32;
    let (mut x0, mut x1, mut y0, mut y1) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
    let mut placed = vec![];
    for (m, bmp) in &glyphs {
        let gx = pen + m.xmin;
        let gy = -(m.ymin + m.height as i32); // top relative to baseline
        x0 = x0.min(gx); x1 = x1.max(gx + m.width as i32);
        y0 = y0.min(gy); y1 = y1.max(gy + m.height as i32);
        placed.push((gx, gy, m.width, m.height, bmp));
        pen += m.advance_width.round() as i32;
    }
    if placed.is_empty() { return Some(DynamicImage::ImageRgba8(img)); }
    let ox = (n as i32 - (x1 - x0)) / 2 - x0;
    let oy = (n as i32 - (y1 - y0)) / 2 - y0;
    for (gx, gy, w, h, bmp) in placed {
        for yy in 0..h {
            for xx in 0..w {
                let cov = bmp[yy * w + xx] as f64 / 255.0;
                if cov == 0.0 { continue; }
                let (px_, py_) = (ox + gx + xx as i32, oy + gy + yy as i32);
                if px_ < 0 || py_ < 0 || px_ >= n as i32 || py_ >= n as i32 { continue; }
                let p = img.get_pixel_mut(px_ as u32, py_ as u32);
                for c in 0..3 { p.0[c] = (p.0[c] as f64 * (1.0 - cov) + 255.0 * cov) as u8; }
            }
        }
    }
    Some(DynamicImage::ImageRgba8(img))
}

// "Sam Smith" → "SS", "sam" → "S"
fn initials(name: &str) -> String {
    name.split_whitespace().filter_map(|w| w.chars().find(|c| c.is_alphanumeric())).take(2).flat_map(|c| c.to_uppercase()).collect()
}

fn trunc(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > width { break; }
        out.push(ch);
        w += cw;
    }
    out
}

struct App {
    guilds: Vec<Guild>,
    dms: Vec<Chan>,
    dms_open: bool,
    msgs: HashMap<String, Vec<Msg>>,
    unread: HashSet<String>,
    current: Option<String>,
    title: String,
    sel: usize,
    off: usize,
    focus_input: bool,
    input: String,
    scroll: usize,
    status: String,
    cmd: UnboundedSender<Cmd>,
    body: Rect,
    side: Rect,
    loading_older: HashSet<String>,
    no_more: HashSet<String>,
    grew: bool,
    last_total: usize,
    picker: Picker,
    imgs: HashMap<String, Option<DynamicImage>>,
    protos: HashMap<(String, u16, u16), Option<Protocol>>,
    img_hits: Vec<(Rect, String)>,
    loading_imgs: HashSet<String>,
    dls: HashMap<String, Dl>,
    vdls: HashMap<String, Dl>,
    reload_pending: bool,
    attach: Option<Attach>,
    cursor: usize,
    popup: Option<Popup>,
    profile: Option<Profile>,
    menu: Option<Menu>,
    /// the current call (if any), the way to talk to the call task, and the clickable call icons
    call: Option<CallUi>,
    calls: Option<UnboundedSender<CallIn>>,
    call_sel: usize,
    call_hits: Vec<(Rect, u8)>,
    call_popup: Rect,
    /// the call window is showing (Esc tucks it into the top-right controls)
    call_open: bool,
    /// ringing loop (incoming / outgoing) and one-shot sounds (connected, ended, busy)
    ring: Option<Sound>,
    sfx: Option<Sound>,
    panel_hits: Vec<(Rect, u8)>,
    editing: Option<i32>,
    read_out: HashMap<String, i32>,
    presence: HashMap<String, String>,
    typing: HashMap<String, HashMap<String, std::time::Instant>>,
    sent_typing: Option<std::time::Instant>,
    voice: Option<VoicePlay>,
    voice_want: Option<String>,
    voices: HashMap<String, Voice>,
    voice_hits: Vec<(Rect, String)>,
    picked: Arc<Mutex<Option<String>>>,
    /// file chosen in the picker for a new profile photo
    picked_photo: Arc<Mutex<Option<String>>>,
    plus_rect: Rect,
    plus_hover: bool,
    rule_ys: (Option<u16>, Vec<u16>),
    /// only errors show in the bottom-left corner, for a few seconds
    err: Option<(String, std::time::Instant)>,
    /// picture/video opened big in the middle of the window (Discord style)
    viewer: Option<String>,
    msg_hits: Vec<(Rect, String)>,
    reply_to: Option<(i32, String)>,
    settings: Option<SettingsUi>,
    prefs: Prefs,
    me: Option<MeInfo>,
    privacy: Option<[u8; 2]>,
    sessions: Option<Vec<SessionInfo>>,
    logged_out: bool,
    settings_row: Rect,
    people: HashMap<String, (Option<Peer>, String)>,
    scaled: HashMap<(String, u16, u16), DynamicImage>,
    players: HashMap<String, Player>,
    anims: HashMap<(String, u16, u16), Anim>,
    /// videos waiting to download (front = most wanted) and the ones downloading now
    vqueue: std::collections::VecDeque<(String, Dl)>,
    vflight: HashSet<String>,
    videos: HashMap<String, Option<PathBuf>>,
    img_tries: HashMap<String, u8>,
    person_hits: Vec<(Rect, String, Peer, String)>,
    invites: HashMap<String, Inv>,
    card_hits: Vec<(Rect, String)>,
    popup_hits: Vec<(Rect, usize)>,
    select_chat: Option<(Option<String>, String)>,
    quit: bool,
}

impl App {
    fn new(cmd: UnboundedSender<Cmd>, picker: Picker) -> Self {
        App {
            guilds: vec![], dms: vec![], dms_open: true,
            msgs: HashMap::new(), unread: HashSet::new(), current: None, title: String::new(),
            sel: 0, off: 0, focus_input: false, input: String::new(), scroll: 0,
            status: "connecting…".into(), cmd, quit: false,
            body: Rect::default(), side: Rect::default(), loading_older: HashSet::new(), no_more: HashSet::new(),
            grew: false, last_total: 0, picker, imgs: HashMap::new(), protos: HashMap::new(), img_hits: vec![], loading_imgs: HashSet::new(), dls: HashMap::new(), vdls: HashMap::new(), reload_pending: false, attach: None, cursor: 0, popup: None, profile: None, menu: None, call: None, calls: None, call_sel: 1, call_hits: vec![], call_popup: Rect::default(), call_open: false, ring: None, sfx: None, panel_hits: vec![], editing: None, read_out: HashMap::new(), presence: HashMap::new(), typing: HashMap::new(), sent_typing: None, voice: None, voice_want: None, voices: HashMap::new(), voice_hits: vec![], picked: Arc::new(Mutex::new(None)), picked_photo: Arc::new(Mutex::new(None)), plus_rect: Rect::default(), plus_hover: false, rule_ys: (None, vec![]), err: None, viewer: None, msg_hits: vec![], reply_to: None, settings: None, prefs: Prefs::load(), me: None, privacy: None, sessions: None, logged_out: false, settings_row: Rect::default(), people: HashMap::new(), scaled: HashMap::new(), players: HashMap::new(), anims: HashMap::new(), vqueue: Default::default(), vflight: HashSet::new(), videos: HashMap::new(), img_tries: HashMap::new(), person_hits: vec![], invites: HashMap::new(), card_hits: vec![], popup_hits: vec![], select_chat: None,
        }
    }

    fn rows(&self) -> Vec<Row> {
        let mut r = vec![Row::DmHeader];
        if self.dms_open { r.extend((0..self.dms.len()).map(Row::Dm)); }
        for (gi, g) in self.guilds.iter().enumerate() {
            r.push(Row::Guild(gi));
            if g.open { r.extend((0..g.chans.len()).map(|ci| Row::Chan(gi, ci))); }
        }
        r.push(Row::Join);
        r.push(Row::Settings);
        r
    }

    fn row_key(&self, r: Row) -> String {
        match r {
            Row::DmHeader => "dms".into(),
            Row::Join => "join".into(),
            Row::Settings => "settings".into(),
            Row::Dm(i) => self.dms[i].id.clone(),
            Row::Guild(g) => format!("g{}", self.guilds[g].id),
            Row::Chan(g, c) => self.guilds[g].chans[c].id.clone(),
        }
    }

    fn sel_key(&self) -> Option<String> {
        self.rows().get(self.sel).map(|&r| self.row_key(r))
    }

    fn restore_sel(&mut self, key: Option<String>) {
        let rows = self.rows();
        if let Some(k) = key {
            if let Some(i) = rows.iter().position(|&r| self.row_key(r) == k) { self.sel = i; return; }
        }
        self.sel = self.sel.min(rows.len().saturating_sub(1));
    }

    fn all_chats(&self) -> impl Iterator<Item = &Chan> {
        self.dms.iter().chain(self.guilds.iter().flat_map(|g| g.chans.iter()))
    }

    fn pref_of(&self, id: &str) -> Option<PeerRef> { self.all_chats().find(|c| c.id == id).map(|c| c.pref) }

    fn apply_dialogs(&mut self, list: Vec<ChatInfo>) {
        let open: HashMap<String, bool> = self.guilds.iter().map(|g| (g.id.clone(), g.open)).collect();
        let mut groups = Guild { id: "groups".into(), name: "Groups".into(), chans: vec![], open: *open.get("groups").unwrap_or(&true) };
        let mut channels = Guild { id: "channels".into(), name: "Channels".into(), chans: vec![], open: *open.get("channels").unwrap_or(&true) };
        self.dms.clear();
        for c in list {
            self.read_out.insert(c.id.clone(), c.read_out);
            if c.unread > 0 && self.current.as_deref() != Some(c.id.as_str()) { self.unread.insert(c.id.clone()); }
            let ch = Chan { id: c.id, name: c.name, pref: c.pref };
            match c.kind { 0 => self.dms.push(ch), 2 => channels.chans.push(ch), _ => groups.chans.push(ch) }
        }
        self.guilds = vec![groups, channels];
        self.reload_pending = false;
    }

    // ↪ author: text for replies whose target is loaded
    fn fix_replies(&mut self, ch: &str) {
        let Some(list) = self.msgs.get_mut(ch) else { return };
        let index: HashMap<String, (String, String)> = list.iter().map(|m| (m.id.clone(), (m.author.clone(), m.text.replace('\n', " ")))).collect();
        for m in list.iter_mut() {
            if m.reply.is_none() {
                if let Some(rid) = m.reply_id {
                    m.reply = Some(match index.get(&rid.to_string()) {
                        Some((a, t)) => format!("↪ {a}: {t}"),
                        None => "↪ reply".into(),
                    });
                }
            }
        }
    }

    // learn who's who from messages that carry full info; fill in the ones that don't
    fn fill_authors(&mut self, ch: &str, list: &mut [Msg]) {
        for m in list.iter() {
            if let Some((k, p)) = &m.av {
                let e = self.people.entry(k.clone()).or_insert((None, String::new()));
                if p.is_some() { e.0 = p.clone(); }
                if !m.author.is_empty() { e.1 = m.author.clone(); }
            }
        }
        let chat_name = self.all_chats().find(|c| c.id == ch).map(|c| c.name.clone()).unwrap_or_else(|| "?".into());
        for m in list.iter_mut() {
            if let Some((k, p)) = m.av.as_mut() {
                if let Some((known, name)) = self.people.get(k.as_str()) {
                    if p.is_none() { *p = known.clone(); }
                    if m.author.is_empty() && !name.is_empty() { m.author = name.clone(); }
                }
            }
            if m.author.is_empty() { m.author = chat_name.clone(); }
        }
    }

    fn remember_media(&mut self, list: &[Msg]) {
        for m in list {
            if let Some(v) = &m.voice { self.voices.insert(v.src.clone(), v.clone()); }
            for im in &m.images {
                self.dls.insert(im.src.clone(), im.dl.clone());
                if let Some(v) = &im.video { self.vdls.insert(im.src.clone(), v.clone()); }
            }
        }
        // preload: queue every video in what just arrived, newest first, long before it's in view
        if self.prefs.autoplay && self.prefs.images {
            for m in list.iter().rev() {
                for im in &m.images {
                    if let Some(v) = &im.video { self.want_video(&im.src, v.clone(), false); }
                }
            }
        }
    }

    /// ask for a video file; `urgent` (on screen / opened) jumps the queue
    fn want_video(&mut self, src: &str, dl: Dl, urgent: bool) {
        if self.videos.contains_key(src) || self.vflight.contains(src) { return; } // ready, failed, or downloading
        if let Some(i) = self.vqueue.iter().position(|(s, _)| s == src) {
            if urgent { let item = self.vqueue.remove(i).unwrap(); self.vqueue.push_front(item); }
        } else if urgent {
            self.vqueue.push_front((src.to_string(), dl));
        } else {
            self.vqueue.push_back((src.to_string(), dl));
        }
        self.pump_videos();
    }

    /// two downloads at a time (each one already fetches 8 pieces in parallel)
    fn pump_videos(&mut self) {
        while self.vflight.len() < 2 {
            let Some((src, dl)) = self.vqueue.pop_front() else { break };
            if self.videos.contains_key(&src) { continue; }
            self.vflight.insert(src.clone());
            let _ = self.cmd.send(Cmd::Video(src, dl));
        }
    }

    // after joining: open the chat once it shows up in the list
    fn try_select(&mut self) {
        let Some((id, name)) = self.select_chat.clone() else { return };
        let found = self.all_chats().find(|c| id.as_deref() == Some(c.id.as_str()) || (!name.is_empty() && c.name == name))
            .map(|c| (c.id.clone(), c.name.clone()));
        if let Some((cid, cname)) = found {
            for g in self.guilds.iter_mut() { if g.chans.iter().any(|c| c.id == cid) { g.open = true; } }
            if self.dms.iter().any(|c| c.id == cid) { self.dms_open = true; }
            self.restore_sel(Some(cid.clone()));
            self.open_channel(cid, cname.clone());
            self.select_chat = None;
            self.popup = None;
            self.status = format!("joined {cname}");
        }
    }

    fn open_channel(&mut self, id: String, title: String) {
        self.unread.remove(&id);
        self.scroll = 0;
        self.title = title;
        self.msgs.entry(id.clone()).or_default();
        self.vqueue.clear();
        if let Some(pref) = self.pref_of(&id) {
            let _ = self.cmd.send(Cmd::Fetch(id.clone(), pref));
            let _ = self.cmd.send(Cmd::MarkRead(pref));
            if self.dms.iter().any(|c| c.id == id) { let _ = self.cmd.send(Cmd::Presence(id.clone(), pref)); }
        }
        self.current = Some(id);
        self.focus_input = true;
    }

    fn activate(&mut self) {
        let Some(&row) = self.rows().get(self.sel) else { return };
        match row {
            Row::DmHeader => self.dms_open = !self.dms_open,
            Row::Join => self.open_join_popup(None),
            Row::Settings => self.open_settings(),
            Row::Guild(g) => self.guilds[g].open = !self.guilds[g].open,
            Row::Dm(i) => { let c = &self.dms[i]; self.open_channel(c.id.clone(), c.name.clone()); }
            Row::Chan(g, c) => {
                let (gu, ch) = (&self.guilds[g], &self.guilds[g].chans[c]);
                let kind = if gu.id == "channels" { "channel" } else { "group" };
                self.open_channel(ch.id.clone(), format!("{}  ·  {kind}", ch.name));
            }
        }
    }

    fn fold(&mut self) {
        let Some(&row) = self.rows().get(self.sel) else { return };
        match row {
            Row::Dm(_) | Row::DmHeader => { self.dms_open = false; self.sel = 0; }
            Row::Join | Row::Settings => {}
            Row::Guild(g) | Row::Chan(g, _) => {
                self.guilds[g].open = false;
                let key = format!("g{}", self.guilds[g].id);
                self.restore_sel(Some(key));
            }
        }
    }

    fn on_event(&mut self, ev: Ev) {
        let key = self.sel_key();
        match ev {
            Ev::Status(st) => self.status = st,
            Ev::Error(st) => {
                self.err = Some((st.clone(), std::time::Instant::now()));
                if let Some(p) = self.popup.as_mut() { p.msg = st.clone(); }
                if let Some(s) = self.settings.as_mut() { s.msg = st.clone(); }
                self.status = st;
            }
            Ev::Dialogs(list) => {
                let first = self.guilds.is_empty() && self.dms.is_empty();
                self.apply_dialogs(list);
                if first { self.status = "connected".into(); }
            }
            Ev::Older(ch, mut list) => {
                self.fill_authors(&ch, &mut list);
                self.loading_older.remove(&ch);
                if list.len() < PAGE { self.no_more.insert(ch.clone()); }
                self.remember_media(&list);
                let mut older = list;
                if let Some(cur) = self.msgs.get_mut(&ch) {
                    older.retain(|m| !cur.iter().any(|x| x.id == m.id));
                    older.append(cur);
                    *cur = older;
                }
                self.fix_replies(&ch);
            }
            Ev::Messages(ch, mut list) => {
                self.fill_authors(&ch, &mut list);
                self.loading_older.remove(&ch);
                if list.len() < PAGE { self.no_more.insert(ch.clone()); } else { self.no_more.remove(&ch); }
                self.remember_media(&list);
                self.msgs.insert(ch.clone(), list);
                self.fix_replies(&ch);
            }
            Ev::New(ch, mut m, outgoing) => {
                // a message from someone ends their "typing…"
                if let Some((k, _)) = &m.av { if let Some(t) = self.typing.get_mut(&ch) { t.remove(k); } }
                self.fill_authors(&ch, std::slice::from_mut(&mut m));
                self.remember_media(std::slice::from_ref(&m));
                if let Some(list) = self.msgs.get_mut(&ch) {
                    if !list.iter().any(|x| x.id == m.id) { list.push(m); }
                }
                self.fix_replies(&ch);
                let is_current = self.current.as_deref() == Some(ch.as_str());
                if is_current && self.scroll > 0 { self.grew = true; }
                if is_current {
                    if let Some(pref) = self.pref_of(&ch) { let _ = self.cmd.send(Cmd::MarkRead(pref)); }
                } else if !outgoing {
                    self.unread.insert(ch.clone());
                    self.notify(&ch);
                }
                // newest chats float to the top of their section; unknown chat → reload the list
                let mut known = false;
                if let Some(i) = self.dms.iter().position(|c| c.id == ch) { let c = self.dms.remove(i); self.dms.insert(0, c); known = true; }
                for g in self.guilds.iter_mut() {
                    if let Some(i) = g.chans.iter().position(|c| c.id == ch) { let c = g.chans.remove(i); g.chans.insert(0, c); known = true; }
                }
                if !known && !self.reload_pending { self.reload_pending = true; let _ = self.cmd.send(Cmd::Dialogs); }
            }
            Ev::Edited(ch, mut m) => {
                self.fill_authors(&ch, std::slice::from_mut(&mut m));
                self.remember_media(std::slice::from_ref(&m));
                if let Some(old) = self.msgs.get_mut(&ch).and_then(|l| l.iter_mut().find(|x| x.id == m.id)) {
                    old.text = m.text;
                    old.raw_text = m.raw_text;
                    old.images = m.images;
                    old.invites = m.invites;
                    old.edited = m.edited;
                    old.reactions = m.reactions;
                }
            }
            Ev::Deleted(ch, ids) => {
                for (k, l) in self.msgs.iter_mut() {
                    // ids without a channel belong to private chats / small groups (one shared numbering)
                    let hit = match &ch { Some(c) => c == k, None => !k.starts_with("-100") };
                    if hit { l.retain(|x| !ids.contains(&x.id)); }
                }
            }
            Ev::Invite(code, info) => {
                let inv = match info {
                    None => Inv::Skip,
                    Some(None) => Inv::Bad,
                    Some(Some(InvInfo { name, members, online, id, kind })) => Inv::Ok { name, members, online, gid: id.unwrap_or_default(), kind },
                };
                self.invites.insert(code, inv);
            }
            Ev::ChatGone(id) => {
                let key = self.sel_key();
                self.dms.retain(|c| c.id != id);
                for g in self.guilds.iter_mut() { g.chans.retain(|c| c.id != id); }
                self.msgs.remove(&id);
                self.unread.remove(&id);
                if self.current.as_deref() == Some(id.as_str()) {
                    self.current = None;
                    self.title.clear();
                    self.reply_to = None;
                    self.editing = None;
                    self.vqueue.clear();
                }
                self.restore_sel(key);
            }
            Ev::Joined(name, id) => {
                self.status = format!("joined {name}");
                if let Some(p) = self.popup.as_mut() { p.msg = "joined, opening…".into(); }
                self.select_chat = Some((id, name));
            }
            Ev::Call(c) => {
                let was_ringing = self.ringing();
                if let Some(mut c) = c {
                    if c.name.is_empty() {
                        c.name = self.all_chats().find(|x| x.id == c.chat).map(|x| x.name.clone())
                            .or_else(|| self.people.get(&format!("av:{}", c.chat)).map(|p| p.1.clone())).unwrap_or_else(|| "Someone".into());
                    }
                    // a new call opens the call window
                    if self.call.is_none() || (c.state == CallState::Ringing && !was_ringing) {
                        self.call_open = true;
                        self.call_sel = if c.state == CallState::Ringing { 1 } else { 0 };
                    }
                    if c.state == CallState::Ringing && !was_ringing {
                        let _ = std::process::Command::new("notify-send").args(["-a", "Telegram", "-u", "critical", "Incoming call", &c.name])
                            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
                    }
                    if c.state == CallState::Ended("missed".into()) && was_ringing {
                        let who = c.name.clone();
                        let _ = std::process::Command::new("notify-send").args(["-a", "Telegram", "Missed call", &who])
                            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
                        if self.current.as_deref() != Some(c.chat.as_str()) { self.unread.insert(c.chat.clone()); }
                    }
                    // sounds like Telegram: ring while ringing, a tone when connected, one when it ends
                    let old = self.call.as_ref().map(|o| o.state.clone());
                    if old.as_ref() != Some(&c.state) {
                        match &c.state {
                            CallState::Ringing => self.ring = Sound::play("call_incoming", true),
                            CallState::Calling => self.ring = Sound::play("call_outgoing", true),
                            CallState::Connecting => {}
                            CallState::Active => { self.ring = None; self.sfx = Sound::play("call_connect", false); }
                            CallState::Ended(why) => {
                                self.ring = None;
                                let busy = why == "busy" || why == "declined";
                                self.sfx = Sound::play(if busy { "call_busy" } else { "call_end" }, false);
                            }
                        }
                    }
                    self.call = Some(c);
                } else if !self.call.as_ref().is_some_and(|c| matches!(c.state, CallState::Ended(_))) {
                    self.call = None;
                }
            }
            Ev::CallGone => { if self.call.as_ref().is_some_and(|c| matches!(c.state, CallState::Ended(_))) { self.call = None; self.call_open = false; self.ring = None; } }
            Ev::Typing(ch, who, on) => {
                let t = self.typing.entry(ch).or_default();
                if on { t.insert(who, std::time::Instant::now()); } else { t.remove(&who); }
            }
            Ev::Presence(ch, st) => { self.presence.insert(ch, st); }
            Ev::ReadOut(ch, max) => { let e = self.read_out.entry(ch).or_insert(0); *e = (*e).max(max); }
            Ev::Reactions(ch, id, list) => {
                if let Some(msg) = self.msgs.get_mut(&ch).and_then(|l| l.iter_mut().find(|x| x.id == id)) { msg.reactions = list; }
            }
            Ev::Me(me) => self.me = Some(me),
            Ev::SettingsMsg(m) => { if let Some(s) = self.settings.as_mut() { s.msg = m; } }
            Ev::Privacy(p) => self.privacy = Some(p),
            Ev::Sessions(s) => self.sessions = Some(s),
            Ev::LoggedOut => { self.logged_out = true; self.quit = true; }
            Ev::Profile(key, info) => {
                if let Some(p) = self.profile.as_mut().filter(|p| p.key == key) { p.info = Some(info); }
            }
            Ev::VideoReady(src, path) => {
                self.vflight.remove(&src);
                // a voice message we were waiting to play
                if self.voice_want.as_deref() == Some(src.as_str()) {
                    self.voice_want = None;
                    let dur = self.voices.get(&src).map_or(0.0, |v| v.dur);
                    self.voice = VoicePlay::start(&src, &path, dur);
                }
                self.videos.insert(src, Some(path));
                self.pump_videos();
            }
            Ev::VideoFailed(src) => { self.vflight.remove(&src); self.videos.insert(src, None); self.pump_videos(); }
            Ev::ImgFailed(src) => {
                // forget the failure so it's tried again (with a better peer if we learn one), max 3 times
                self.loading_imgs.remove(&src);
                let n = self.img_tries.entry(src.clone()).or_insert(0);
                *n += 1;
                if *n < 3 { self.imgs.remove(&src); } else { self.imgs.insert(src, None); }
            }
            Ev::Img(src, img) => {
                self.loading_imgs.remove(&src);
                if matches!(self.imgs.get(&src), Some(Some(_))) {
                    let (a, b) = (format!("{src}@"), format!("{src}#"));
                    self.protos.retain(|k, _| k.0 != src && !k.0.starts_with(&a) && !k.0.starts_with(&b));
                    self.scaled.retain(|k, _| k.0 != src);
                }
                self.imgs.insert(src, img);
            }
        }
        self.restore_sel(key);
        self.try_select();
    }

    // ctrl+v / empty terminal paste: image (or copied image file) → attachment, text → input
    fn paste_clipboard(&mut self) {
        self.focus_input = true;
        let run = |args: &[&str]| std::process::Command::new("wl-paste").args(args).output().ok()
            .filter(|o| o.status.success()).map(|o| o.stdout);
        let Some(types) = run(&["--list-types"]) else { self.status = "clipboard is empty".into(); return };
        let types: Vec<String> = String::from_utf8_lossy(&types).lines().map(String::from).collect();
        if let Some(t) = types.iter().find(|t| *t == "image/png").or(types.iter().find(|t| t.starts_with("image/"))) {
            if let Some(data) = run(&["--type", t]) {
                let ext = t.trim_start_matches("image/").replace("jpeg", "jpg");
                self.set_attach(Attach { name: format!("clipboard.{ext}"), mime: t.clone(), data });
                return;
            }
        }
        if types.iter().any(|t| t == "text/uri-list") {
            if let Some(list) = run(&["--type", "text/uri-list"]) {
                let list = String::from_utf8_lossy(&list).to_string();
                if let Some(path) = list.lines().find_map(|l| l.trim().strip_prefix("file://")).map(percent_decode) {
                    match fs::read(&path) {
                        Ok(data) => {
                            let name = path.rsplit('/').next().unwrap_or("file").to_string();
                            let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
                            let mime = match ext.as_str() {
                                "png" => "image/png", "jpg" | "jpeg" => "image/jpeg", "gif" => "image/gif", "webp" => "image/webp",
                                "mp4" => "video/mp4", "webm" => "video/webm", "txt" => "text/plain", "pdf" => "application/pdf",
                                _ => "application/octet-stream",
                            }.to_string();
                            self.set_attach(Attach { name, mime, data });
                        }
                        Err(e) => self.status = format!("can't read {path}: {e}"),
                    }
                    return;
                }
            }
        }
        match run(&["--no-newline"]) {
            Some(t) if !t.is_empty() => { let t = String::from_utf8_lossy(&t).replace('\r', ""); self.ins(&t); }
            _ => self.status = "nothing to paste".into(),
        }
    }

    fn set_attach(&mut self, a: Attach) {
        if a.data.len() > 50 * 1024 * 1024 {
            self.status = format!("{} is {} MB, this client sends up to 50 MB", a.name, a.data.len() / 1024 / 1024);
            return;
        }
        self.status = format!("attached {} · ⏎ sends · ctrl+x removes", a.name);
        self.attach = Some(a);
    }

    fn on_paste(&mut self, text: String) {
        if let Some(p) = self.popup.as_mut() {
            if p.entering { p.text.push_str(text.trim()); }
            return;
        }
        if text.trim().is_empty() { self.paste_clipboard(); return; }
        self.focus_input = true;
        self.ins(&text.replace('\r', ""));
    }

    fn byte_at(&self, ci: usize) -> usize {
        self.input.char_indices().nth(ci).map_or(self.input.len(), |x| x.0)
    }
    fn input_len(&self) -> usize { self.input.chars().count() }
    fn ins(&mut self, t: &str) {
        self.cursor = self.cursor.min(self.input_len());
        let b = self.byte_at(self.cursor);
        self.input.insert_str(b, t);
        self.cursor += t.chars().count();
    }
    fn word_left(&self) -> usize {
        let c: Vec<char> = self.input.chars().collect();
        let mut i = self.cursor.min(c.len());
        while i > 0 && c[i - 1].is_whitespace() { i -= 1; }
        while i > 0 && !c[i - 1].is_whitespace() { i -= 1; }
        i
    }
    fn word_right(&self) -> usize {
        let c: Vec<char> = self.input.chars().collect();
        let mut i = self.cursor.min(c.len());
        while i < c.len() && c[i].is_whitespace() { i += 1; }
        while i < c.len() && !c[i].is_whitespace() { i += 1; }
        i
    }
    fn delete_range(&mut self, a: usize, b: usize) {
        let (ba, bb) = (self.byte_at(a), self.byte_at(b));
        self.input.replace_range(ba..bb, "");
        self.cursor = a;
    }

    fn is_member(&self, gid: &str) -> bool { !gid.is_empty() && self.all_chats().any(|c| c.id == gid) }

    fn request_invite(&mut self, code: &str) {
        if !self.invites.contains_key(code) {
            self.invites.insert(code.to_string(), Inv::Loading);
            let _ = self.cmd.send(Cmd::InviteInfo(code.to_string()));
        }
    }

    fn open_join_popup(&mut self, code: Option<String>) {
        if let Some(c) = &code { self.request_invite(c); }
        self.popup = Some(Popup {
            entering: code.is_none(), text: String::new(), code: code.unwrap_or_default(),
            sel: 0, msg: String::new(), rect: Rect::default(),
        });
    }

    fn popup_activate(&mut self) {
        let Some(p) = self.popup.as_mut() else { return };
        if p.sel == 1 { self.popup = None; return; }
        if p.entering {
            let code = invite_code(&p.text);
            if code.is_empty() { p.msg = "paste an invite link first".into(); return; }
            p.code = code.clone();
            p.entering = false;
            p.msg.clear();
            self.request_invite(&code);
            return;
        }
        let code = p.code.clone();
        match self.invites.get(&code) {
            Some(Inv::Ok { gid, name, .. }) if self.is_member(gid) => {
                self.select_chat = Some((Some(gid.clone()), name.clone()));
                self.popup = None;
            }
            Some(Inv::Ok { .. }) => {
                if let Some(p) = self.popup.as_mut() { p.msg = "joining…".into(); }
                let _ = self.cmd.send(Cmd::Join(code));
            }
            Some(Inv::Bad) | Some(Inv::Skip) => self.popup = None,
            _ => if let Some(p) = self.popup.as_mut() { p.msg = "still loading…".into(); },
        }
    }

    fn notify(&self, ch: &str) {
        if !self.prefs.notify { return; }
        let dm = self.dms.iter().find(|c| c.id == ch);
        let chat = dm.or_else(|| self.guilds.iter().flat_map(|g| g.chans.iter()).find(|c| c.id == ch));
        let Some(chat) = chat else { return };
        if dm.is_none() && !self.prefs.notify_groups { return; }
        let Some(m) = self.msgs.get(ch).and_then(|l| l.last()) else {
            // chat not loaded: still say something
            let _ = std::process::Command::new("notify-send").args(["-a", "Telegram", &chat.name, "New message"]).spawn();
            return;
        };
        let title = if dm.is_some() { chat.name.clone() } else { format!("{} · {}", m.author, chat.name) };
        let body = if self.prefs.preview { trunc(&m.text, 200) } else { "New message".into() };
        let _ = std::process::Command::new("notify-send").args(["-a", "Telegram", &title, &body])
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
    }

    fn open_settings(&mut self) {
        let _ = self.cmd.send(Cmd::Me);
        self.settings = Some(SettingsUi { page: Page::Main, sel: 0, edit: None, msg: String::new(), rect: Rect::default(), hits: vec![], confirm: None });
    }

    fn settings_items(&self, page: Page) -> Vec<Item> {
        let it = |l: &str, v: String, a: Act| Item { label: l.into(), value: v, act: a };
        let onoff = |b: bool| if b { "On".to_string() } else { "Off".to_string() };
        match page {
            Page::Main => vec![
                it("My Account", String::new(), Act::Nav(Page::Account)),
                it("Notifications", onoff(self.prefs.notify), Act::Nav(Page::Notify)),
                it("Privacy and Security", String::new(), Act::Nav(Page::Privacy)),
                it("Chat Settings", String::new(), Act::Nav(Page::Chat)),
                it("Advanced", String::new(), Act::Nav(Page::Advanced)),
                it("Log Out", String::new(), Act::Nav(Page::LogOut)),
            ],
            Page::Account => {
                let me = self.me.as_ref();
                let name = me.map(|m| format!("{} {}", m.first, m.last).trim().to_string()).unwrap_or_default();
                vec![
                    it("Name", name, Act::Edit(0)),
                    it("Username", me.map(|m| if m.username.is_empty() { "none".into() } else { format!("@{}", m.username) }).unwrap_or_default(), Act::Edit(1)),
                    it("Bio", me.map(|m| if m.bio.is_empty() { "none".into() } else { m.bio.clone() }).unwrap_or_default(), Act::Edit(2)),
                    it("Phone", me.map(|m| m.phone.clone()).unwrap_or_default(), Act::Info),
                    it("Profile photo", "change…".into(), Act::Photo),
                ]
            }
            Page::Notify => vec![
                it("Desktop notifications", onoff(self.prefs.notify), Act::Toggle(0)),
                it("Groups and channels", onoff(self.prefs.notify_groups), Act::Toggle(1)),
                it("Show message text", onoff(self.prefs.preview), Act::Toggle(2)),
            ],
            Page::Privacy => {
                let p = self.privacy;
                let v = |i: usize| p.map(|p| PRIVACY[p[i] as usize].to_string()).unwrap_or_else(|| "…".into());
                vec![
                    it("Last seen & online", v(0), Act::Cycle(0)),
                    it("Profile photos", v(1), Act::Cycle(1)),
                    it("Active sessions", self.sessions.as_ref().map(|s| s.len().to_string()).unwrap_or_default(), Act::Nav(Page::Sessions)),
                ]
            }
            Page::Sessions => match &self.sessions {
                None => vec![it("loading…", String::new(), Act::Info)],
                Some(list) => list.iter().map(|s| Item {
                    label: format!("{} · {}", s.app, s.device),
                    value: if s.current { "this device".into() } else { format!("{} · {}", s.place, s.active) },
                    act: if s.current { Act::Info } else { Act::EndSession(s.hash) },
                }).collect(),
            },
            Page::Chat => vec![
                it("Show images", onoff(self.prefs.images), Act::Toggle(3)),
                it("Show profile pictures", onoff(self.prefs.avatars), Act::Toggle(4)),
                it("Autoplay videos and GIFs", onoff(self.prefs.autoplay), Act::Toggle(5)),
            ],
            Page::Advanced => {
                let size: u64 = fs::read_dir(backend_cache_dir()).map(|d| d.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()).unwrap_or(0);
                vec![
                    it("Clear downloaded images", format!("{:.1} MB", size as f64 / 1e6), Act::Clear),
                    it("Settings folder", "~/.config/telegram-tui".into(), Act::Info),
                ]
            }
            Page::LogOut => vec![
                it("Log out of telegram-tui", String::new(), Act::LogOut),
                it("Cancel", String::new(), Act::Nav(Page::Main)),
            ],
        }
    }

    fn settings_activate(&mut self) {
        let Some(s) = self.settings.as_ref() else { return };
        let (page, sel) = (s.page, s.sel);
        let items = self.settings_items(page);
        let Some(item) = items.get(sel) else { return };
        let act = item.act.clone();
        let value = item.value.clone();
        let s = self.settings.as_mut().unwrap();
        s.msg.clear();
        if !matches!(act, Act::EndSession(_)) { s.confirm = None; }
        match act {
            Act::Nav(p) => {
                s.page = p;
                s.sel = 0;
                match p {
                    Page::Privacy => { let _ = self.cmd.send(Cmd::GetPrivacy); let _ = self.cmd.send(Cmd::Sessions); }
                    Page::Sessions => { let _ = self.cmd.send(Cmd::Sessions); }
                    Page::Account => { let _ = self.cmd.send(Cmd::Me); }
                    _ => {}
                }
            }
            Act::Toggle(i) => self.prefs.toggle(i),
            Act::Edit(i) => {
                let v = if value == "none" { String::new() } else { value.trim_start_matches('@').to_string() };
                s.edit = Some((i, v));
            }
            Act::Cycle(i) => {
                if let Some(p) = self.privacy.as_mut() {
                    p[i as usize] = (p[i as usize] + 1) % 3;
                    let _ = self.cmd.send(Cmd::SetPrivacy(i, p[i as usize]));
                }
            }
            Act::EndSession(h) => {
                if s.confirm == Some(h) {
                    s.confirm = None;
                    s.msg = "ending session…".into();
                    let _ = self.cmd.send(Cmd::EndSession(h));
                    let _ = self.cmd.send(Cmd::Sessions);
                } else {
                    s.confirm = Some(h);
                    s.msg = "press Enter again to end this session (log that device out)".into();
                }
            }
            Act::Photo => {
                s.msg = "choose a picture in the file picker…".into();
                spawn_picker(Arc::clone(&self.picked_photo), "Choose a profile photo");
            }
            Act::Clear => {
                let _ = fs::remove_dir_all(backend_cache_dir());
                s.msg = "downloaded images cleared".into();
            }
            Act::LogOut => { s.msg = "logging out…".into(); let _ = self.cmd.send(Cmd::LogOut); }
            Act::Info => {}
        }
    }

    fn settings_save_edit(&mut self) {
        let Some(s) = self.settings.as_mut() else { return };
        let Some((field, text)) = s.edit.take() else { return };
        let text = text.trim().to_string();
        s.msg = "saving…".into();
        match field {
            0 => {
                let (first, last) = text.split_once(' ').map(|(a, b)| (a.to_string(), b.trim().to_string())).unwrap_or((text.clone(), String::new()));
                if first.is_empty() { s.msg = "name can't be empty".into(); return; }
                let _ = self.cmd.send(Cmd::SaveName(first, last));
            }
            1 => { let _ = self.cmd.send(Cmd::SaveUsername(text.trim_start_matches('@').to_string())); }
            _ => {
                if text.chars().count() > 70 { s.msg = "bio can be at most 70 characters".into(); return; }
                let _ = self.cmd.send(Cmd::SaveBio(text));
            }
        }
    }

    fn settings_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.settings.as_ref().map_or(0, |s| self.settings_items(s.page).len());
        let Some(s) = self.settings.as_mut() else { return };
        if let Some((_, text)) = s.edit.as_mut() {
            match k.code {
                KeyCode::Esc => s.edit = None,
                KeyCode::Enter => self.settings_save_edit(),
                KeyCode::Backspace => { text.pop(); }
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Char(c) if !ctrl => text.push(c),
                _ => {}
            }
            return;
        }
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => s.sel = s.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => s.sel = (s.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.settings_activate(),
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => {
                s.confirm = None;
                s.msg.clear();
                match s.page {
                    Page::Main => self.settings = None,
                    Page::Sessions => { s.page = Page::Privacy; s.sel = 2; }
                    p => {
                        s.sel = [Page::Account, Page::Notify, Page::Privacy, Page::Chat, Page::Advanced, Page::LogOut].iter().position(|x| *x == p).unwrap_or(0);
                        s.page = Page::Main;
                    }
                }
            }
            KeyCode::Char('q') => self.settings = None,
            _ => {}
        }
    }

    fn draw_settings(&mut self, f: &mut Frame, grey: Style, bold: Style) {
        let area = f.area();
        let Some(s) = self.settings.as_ref() else { return };
        let (page, edit, msg) = (s.page, s.edit.clone(), s.msg.clone());
        let items = self.settings_items(page);
        let sel = s.sel.min(items.len().saturating_sub(1));
        let fs = self.picker.font_size();
        let (fw, fh) = (fs.width.max(1) as f64, fs.height.max(1) as f64);
        let pw = 56.min(area.width.saturating_sub(4));
        let iw = pw.saturating_sub(2) as usize;
        let header = if page == Page::Main { 5u16 } else { 0 };
        let msg_lines = if msg.is_empty() { vec![] } else { wrap(&msg, iw.saturating_sub(4)) };
        let ph = (header + items.len() as u16 + 2 + if page == Page::Main { 2 } else { 1 } + msg_lines.len() as u16 + 1)
            .min(area.height.saturating_sub(2));
        let rect = Rect { x: area.x + (area.width - pw) / 2, y: area.y + area.height.saturating_sub(ph) / 2, width: pw, height: ph };
        f.render_widget(ratatui::widgets::Clear, rect);
        let title = match page {
            Page::Main => " Settings ".to_string(),
            Page::Account => " Settings › My Account ".into(),
            Page::Notify => " Settings › Notifications ".into(),
            Page::Privacy => " Settings › Privacy and Security ".into(),
            Page::Sessions => " Privacy › Active Sessions ".into(),
            Page::Chat => " Settings › Chat Settings ".into(),
            Page::Advanced => " Settings › Advanced ".into(),
            Page::LogOut => " Log Out ".into(),
        };
        let block = Block::bordered().border_style(grey).title(Span::styled(title, bold));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        let mut lines: Vec<Line> = vec![];
        let mut pic: Option<(String, Rect)> = None;
        if page == Page::Main {
            // you: picture + name, phone, @username (like Telegram's settings header)
            let (av_r, av_c) = (4u16, ((4.0 * fh / fw).round() as u16).clamp(4, 12));
            let tx = av_c as usize + 3;
            let me = self.me.as_ref();
            let name = me.map(|m| format!("{} {}", m.first, m.last).trim().to_string()).unwrap_or_else(|| "loading…".into());
            let phone = me.map(|m| m.phone.clone()).unwrap_or_default();
            let user = me.map(|m| if m.username.is_empty() { String::new() } else { format!("@{}", m.username) }).unwrap_or_default();
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![Span::raw(" ".repeat(tx)), Span::styled(trunc(&name, iw - tx), bold)]));
            lines.push(Line::styled(format!("{}{}", " ".repeat(tx), trunc(&phone, iw - tx)), Style::new()));
            lines.push(Line::styled(format!("{}{}", " ".repeat(tx), trunc(&user, iw - tx)), grey));
            lines.push(Line::styled("─".repeat(iw), grey));
            if let Some(me) = self.me.as_ref() {
                let (key, peer) = (me.key.replacen("av:", "avbig:", 1), me.peer.clone());
                let seed = seed_of(&me.key, &name);
                if !self.imgs.contains_key(&key) { self.imgs.insert(key.clone(), None); let _ = self.cmd.send(Cmd::BigAvatar(key.clone(), peer)); }
                let k = if matches!(self.imgs.get(&key), Some(Some(_))) { Some(key) } else { self.placeholder(seed, &name) };
                if let Some(k) = k { pic = Some((k, Rect { x: inner.x + 1, y: inner.y + 1, width: av_c, height: av_r })); }
            }
        }
        let first_item_y = inner.y + lines.len() as u16;
        let mut hits = vec![];
        for (i, item) in items.iter().enumerate() {
            if page == Page::Main && i == items.len() - 1 { lines.push(Line::styled("─".repeat(iw), grey)); }
            let y = inner.y + lines.len() as u16;
            hits.push((Rect { x: inner.x, y, width: inner.width, height: 1 }, i));
            let arrow = if matches!(item.act, Act::Nav(_)) && page != Page::LogOut { " ›" } else { "" };
            let line = match &edit {
                Some((_, text)) if i == sel => {
                    let label = format!("  {}: ", item.label);
                    let room = iw.saturating_sub(label.width() + 2);
                    let mut shown = text.as_str();
                    while shown.width() > room { let mut c = shown.chars(); c.next(); shown = c.as_str(); }
                    f.set_cursor_position((inner.x + (label.width() + shown.width()) as u16, y));
                    Line::from(vec![Span::styled(label, bold), Span::styled(format!("{shown}{}", " ".repeat(room.saturating_sub(shown.width()) + 2)), Style::new().add_modifier(Modifier::UNDERLINED))])
                }
                _ => {
                    let left = format!("  {}", item.label);
                    let right = format!("{}{arrow}  ", trunc(&item.value, iw.saturating_sub(left.width() + 6)));
                    let gap = iw.saturating_sub(left.width() + right.width());
                    let danger = matches!(item.act, Act::Nav(Page::LogOut) | Act::LogOut);
                    let base = if danger { bold } else { Style::new() };
                    if i == sel {
                        Line::styled(format!("{left}{}{right}", " ".repeat(gap)), Style::new().add_modifier(Modifier::REVERSED))
                    } else {
                        Line::from(vec![Span::styled(left, base), Span::raw(" ".repeat(gap)), Span::styled(right, grey)])
                    }
                }
            };
            lines.push(line);
        }
        let _ = first_item_y;
        lines.push(Line::raw(""));
        for l in &msg_lines { lines.push(Line::styled(format!("  {l}"), grey)); }
        f.render_widget(Paragraph::new(lines), inner);
        if let Some((k, r)) = pic {
            let key = (k.clone(), r.width, r.height);
            if !self.protos.contains_key(&key) {
                let proto = self.imgs.get(&k).and_then(|o| o.clone()).and_then(|img| self.picker.new_protocol(img, Size::new(r.width, r.height), Resize::Fit(None)).ok());
                self.protos.insert(key.clone(), proto);
            }
            if let Some(Some(proto)) = self.protos.get(&key) { f.render_widget(Image::new(proto), r); }
        }
        if let Some(s) = self.settings.as_mut() { s.rect = rect; s.hits = hits; s.sel = sel; }
    }

    /// tell the chat we're typing (at most every 4 s, like the apps)
    fn send_typing(&mut self) {
        if self.sent_typing.is_some_and(|t| t.elapsed() < Duration::from_secs(4)) { return; }
        if let Some(pref) = self.current.clone().and_then(|c| self.pref_of(&c)) {
            self.sent_typing = Some(std::time::Instant::now());
            let _ = self.cmd.send(Cmd::Typing(pref));
        }
    }

    /// the + button: a normal desktop file-picker window; the chat keeps running meanwhile
    fn pick_file(&mut self) { spawn_picker(Arc::clone(&self.picked), "Send a file"); }

    /// a picked picture becomes the profile photo: square crop from the middle, max 1280 px, JPEG (done off the UI thread)
    fn set_photo(&mut self, path: &str) {
        let (cmd, path) = (self.cmd.clone(), path.to_string());
        if let Some(s) = self.settings.as_mut() { s.msg = "preparing photo…".into(); }
        std::thread::spawn(move || {
            let Ok(img) = image::open(&path) else { return };
            let (w, h) = (img.width(), img.height());
            let side = w.min(h);
            let mut sq = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
            if side > 1280 { sq = sq.resize_exact(1280, 1280, image::imageops::FilterType::Lanczos3); }
            let mut jpeg = Vec::new();
            if sq.to_rgb8().write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).is_ok() {
                let _ = cmd.send(Cmd::SetPhoto(jpeg));
            }
        });
    }

    /// attach a picked file (sent with Enter, the text becomes its caption)
    fn attach_file(&mut self, path: &str) {
        match fs::read(path) {
            Ok(data) => {
                let name = path.rsplit('/').next().unwrap_or("file").to_string();
                let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
                let mime = match ext.as_str() {
                    "png" => "image/png", "jpg" | "jpeg" => "image/jpeg", "gif" => "image/gif", "webp" => "image/webp",
                    "mp4" => "video/mp4", "webm" => "video/webm", "mov" => "video/quicktime", "mp3" => "audio/mpeg", "ogg" | "opus" => "audio/ogg",
                    "txt" => "text/plain", "pdf" => "application/pdf", "zip" => "application/zip",
                    _ => "application/octet-stream",
                }.to_string();
                self.set_attach(Attach { name, mime, data });
                self.focus_input = true;
            }
            Err(e) => self.status = format!("can't read {path}: {e}"),
        }
    }

    fn toggle_voice(&mut self, src: &str) {
        if self.voice.as_ref().is_some_and(|v| v.src == src) { self.voice = None; return; }
        self.voice = None;
        match self.videos.get(src) {
            Some(Some(path)) => {
                let dur = self.voices.get(src).map_or(0.0, |v| v.dur);
                self.voice = VoicePlay::start(src, &path.clone(), dur);
            }
            _ => {
                if let Some(v) = self.voices.get(src).cloned() {
                    self.voice_want = Some(src.to_string());
                    self.videos.remove(src);
                    self.vflight.insert(src.to_string());
                    let _ = self.cmd.send(Cmd::Video(src.to_string(), v.dl));
                }
            }
        }
    }

    fn ringing(&self) -> bool { self.call.as_ref().is_some_and(|c| c.state == CallState::Ringing) }

    fn panel_open(&self) -> bool { self.call.is_some() && (self.call_open || self.ringing()) }

    /// the call window's buttons for the current state: (label, action)
    fn panel_buttons(&self) -> Vec<(String, u8)> {
        let Some(c) = &self.call else { return vec![] };
        match c.state {
            CallState::Ringing => vec![("Decline".into(), 10), ("Accept".into(), 11)],
            CallState::Calling | CallState::Connecting => vec![(if c.muted { "Unmute".into() } else { "Mute".into() }, 2), ("End".into(), 4)],
            CallState::Active => vec![
                (if c.muted { "Unmute".into() } else { "Mute".into() }, 2),
                (if c.screen { "Stop".into() } else { "Screen".into() }, 3),
                ("End".into(), 4),
            ],
            CallState::Ended(_) => vec![],
        }
    }

    /// a Telegram icon as a cached picture; returns its key in `imgs`
    fn icon(&mut self, name: &str, circle: Option<[u8; 3]>, tint: [u8; 3], px: u32) -> Option<String> {
        let key = format!("icon:{name}:{circle:?}:{tint:?}:{px}");
        if !self.imgs.contains_key(&key) { let img = icon_image(name, circle, tint, px); self.imgs.insert(key.clone(), img); }
        matches!(self.imgs.get(&key), Some(Some(_))).then_some(key)
    }

    /// draw a cached picture (from `imgs`) into a cell box
    fn draw_pic(&mut self, f: &mut Frame, key: &str, rect: Rect) {
        let pk = (key.to_string(), rect.width, rect.height);
        if !self.protos.contains_key(&pk) {
            let proto = self.imgs.get(key).and_then(|o| o.clone()).and_then(|img| self.picker.new_protocol(img, Size::new(rect.width, rect.height), Resize::Fit(None)).ok());
            self.protos.insert(pk.clone(), proto);
        }
        if let Some(Some(p)) = self.protos.get(&pk) { f.render_widget(Image::new(p), rect); }
    }

    fn panel_press(&mut self, act: u8) {
        match act {
            10 => self.call_send(CallIn::Decline),
            11 => { self.call_send(CallIn::Accept); self.call_sel = 0; }
            a => self.call_action(a),
        }
    }

    fn call_send(&mut self, m: CallIn) {
        if let Some(c) = &self.calls { let _ = c.send(m); }
    }

    /// top-right icons: 1 call, 2 mute, 3 screen, 4 hang up
    fn call_action(&mut self, a: u8) {
        let (muted, screen) = self.call.as_ref().map_or((false, false), |c| (c.muted, c.screen));
        match a {
            1 => {
                let Some(cur) = self.current.clone() else { return };
                let Some(c) = self.dms.iter().find(|c| c.id == cur) else { return };
                let (pref, name) = (c.pref, c.name.clone());
                self.call = Some(CallUi { chat: cur, name: name.clone(), state: CallState::Calling, incoming: false, since: None, muted: false, screen: false, emojis: String::new() });
                self.call_open = true;
                self.call_sel = 0;
                self.ring = Sound::play("call_outgoing", true);
                self.call_send(CallIn::Start(pref, name));
            }
            2 => self.call_send(CallIn::Mute(!muted)),
            3 => self.call_send(CallIn::Screen(!screen)),
            4 => self.call_send(CallIn::Hangup),
            5 => self.call_open = true,
            _ => {}
        }
    }

    fn call_key(&mut self, k: KeyEvent) {
        let n = self.panel_buttons().len();
        match k.code {
            KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => self.call_sel = self.call_sel.saturating_sub(1),
            KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => self.call_sel = (self.call_sel + 1).min(n.saturating_sub(1)),
            KeyCode::Enter => { if let Some((_, a)) = self.panel_buttons().get(self.call_sel).cloned() { self.panel_press(a); } }
            KeyCode::Char('m') if !self.ringing() => self.call_action(2),
            // Esc: an incoming call is declined, a running one just tucks away
            KeyCode::Esc if self.ringing() => self.call_send(CallIn::Decline),
            KeyCode::Char('g') if !self.ringing() => self.call_open = false,
            _ => {}
        }
    }

    /// where the call panel sits (centered)
    fn panel_rect(&self, area: Rect) -> Rect {
        let (w, h) = (50u16.min(area.width.saturating_sub(4)), 19u16.min(area.height.saturating_sub(2)));
        Rect { x: area.x + (area.width - w) / 2, y: area.y + area.height.saturating_sub(h) / 2, width: w, height: h }
    }

    /// the call window: big picture, name, status, security emojis and the buttons
    fn draw_call_panel(&mut self, f: &mut Frame, grey: Style, bold: Style) {
        let Some(c) = self.call.clone() else { return };
        let fs = self.picker.font_size();
        let (fw, fh) = (fs.width.max(1) as f64, fs.height.max(1) as f64);
        let (av_r, av_c) = (6u16, ((6.0 * fh / fw).round() as u16).clamp(6, 20));
        let rect = self.panel_rect(f.area());
        f.render_widget(ratatui::widgets::Clear, rect);
        let title = if c.state == CallState::Ringing { " Incoming call " } else { " Call " };
        let block = Block::bordered().border_style(grey).title(Span::styled(title, bold));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        let iw = inner.width as usize;
        // picture: big one if we have it, else the small one, else the colored initials
        let key = format!("av:{}", c.chat);
        let big = format!("avbig:{}", c.chat);
        if !self.imgs.contains_key(&big) {
            if let Some(Some(p)) = self.people.get(&key).map(|x| x.0.clone()) {
                self.imgs.insert(big.clone(), None);
                let _ = self.cmd.send(Cmd::BigAvatar(big.clone(), p));
            }
        }
        let pic = if matches!(self.imgs.get(&big), Some(Some(_))) { Some(big) }
            else if matches!(self.imgs.get(&key), Some(Some(_))) { Some(key.clone()) }
            else { self.placeholder(seed_of(&key, &c.name), &c.name) };
        let av = Rect { x: inner.x + inner.width.saturating_sub(av_c) / 2, y: inner.y + 1, width: av_c.min(inner.width), height: av_r };
        let status = match &c.state {
            CallState::Ringing => "Telegram voice call".to_string(),
            CallState::Calling => "calling…".to_string(),
            CallState::Connecting => "connecting…".to_string(),
            CallState::Active => {
                let t = c.since.map(|s| clock(s.elapsed().as_secs_f64())).unwrap_or_default();
                let mut extra = vec![];
                if c.muted { extra.push("muted"); }
                if c.screen { extra.push("sharing screen"); }
                if extra.is_empty() { t } else { format!("{t} · {}", extra.join(" · ")) }
            }
            CallState::Ended(why) => why.clone(),
        };
        let mut lines = vec![
            Line::styled(format!("{:^iw$}", trunc(&c.name, iw)), bold),
            Line::styled(format!("{:^iw$}", status), grey),
        ];
        if c.state == CallState::Active && !c.emojis.is_empty() {
            let e = c.emojis.clone();
            let pad = iw.saturating_sub(e.width()) / 2;
            lines.push(Line::raw(format!("{}{e}", " ".repeat(pad))));
        }
        f.render_widget(Paragraph::new(lines), Rect { y: av.bottom() + 1, height: 3, ..inner });
        // buttons, centered; the selected one inverted (keys and mouse move the same highlight)
        let btns = self.panel_buttons();
        self.call_sel = self.call_sel.min(btns.len().saturating_sub(1));
        let (br, bc) = (3u16, ((3.0 * fh / fw).round() as u16).clamp(3, 9));
        let slot = (bc + 4).max(10);
        let label_y = inner.bottom().saturating_sub(2);
        let icon_y = label_y.saturating_sub(br);
        let mut x = inner.x + inner.width.saturating_sub(slot * btns.len() as u16) / 2;
        self.panel_hits.clear();
        let sel = Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let mut pics: Vec<(String, Rect)> = vec![];
        for (i, (label, act)) in btns.iter().enumerate() {
            // Telegram's look: grey circles, white when switched on, red to hang up, green to answer
            let (name, circle, tint) = match act {
                2 if c.muted => ("call_record_muted", WHITE, DARK),
                2 => ("group_calls_unmuted", GREY_BTN, WHITE),
                3 if c.screen => ("video_mini_screencast", WHITE, DARK),
                3 => ("video_mini_screencast", GREY_BTN, WHITE),
                11 => ("call_answer", GREEN, WHITE),
                _ => ("call_discard", RED, WHITE),
            };
            let ir = Rect { x: x + (slot - bc) / 2, y: icon_y, width: bc, height: br };
            match self.icon(name, Some(circle), tint, 120) {
                Some(k) => pics.push((k, ir)),
                None => f.render_widget(Paragraph::new(Line::styled(format!("[{label}]"), bold).centered()), Rect { y: icon_y + 1, height: 1, x, width: slot }),
            }
            let st = if i == self.call_sel { sel } else { grey };
            let lw = label.width() as u16 + 2;
            f.render_widget(Paragraph::new(Line::styled(format!(" {label} "), st)), Rect { x: x + slot.saturating_sub(lw) / 2, y: label_y, width: lw.min(slot), height: 1 });
            self.panel_hits.push((Rect { x, y: icon_y, width: slot, height: br + 1 }, *act));
            x += slot;
        }
        for (k, r) in pics { self.draw_pic(f, &k, r); }
        if c.state != CallState::Ringing && !matches!(c.state, CallState::Ended(_)) {
            f.render_widget(Paragraph::new(Line::styled("ctrl+g: hide (the call keeps going) · m: mute", grey).centered()), Rect { y: inner.bottom().saturating_sub(1), height: 1, ..inner });
        }
        if let Some(k) = pic {
            let pk = (k.clone(), av.width, av.height);
            if !self.protos.contains_key(&pk) {
                let proto = self.imgs.get(&k).and_then(|o| o.clone()).and_then(|img| self.picker.new_protocol(img, Size::new(av.width, av.height), Resize::Fit(None)).ok());
                self.protos.insert(pk.clone(), proto);
            }
            if let Some(Some(p)) = self.protos.get(&pk) { f.render_widget(Image::new(p), av); }
        }
        self.call_popup = rect;
    }

    fn menu_key(&mut self, k: KeyEvent) {
        let Some(menu) = self.menu.as_mut() else { return };
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => self.menu = None,
            KeyCode::Up | KeyCode::Char('k') => { menu.sel = menu.sel.saturating_sub(1); menu.confirm = false; }
            KeyCode::Down | KeyCode::Char('j') => { menu.sel = (menu.sel + 1).min(menu.items.len().saturating_sub(1)); menu.confirm = false; }
            KeyCode::Enter => self.menu_activate(),
            _ => {}
        }
    }

    fn menu_activate(&mut self) {
        let Some(menu) = self.menu.as_mut() else { return };
        if let Some(item @ (MItem::DeleteChat | MItem::DeleteBoth | MItem::Leave(_))) = menu.items.get(menu.sel).cloned() {
            if !menu.confirm { menu.confirm = true; return; }
            let id = menu.msg.clone();
            self.menu = None;
            if let Some(pref) = self.pref_of(&id) { let _ = self.cmd.send(Cmd::DeleteChat(id, pref, item == MItem::DeleteBoth)); }
            return;
        }
        let Some(ch) = self.current.clone() else { self.menu = None; return };
        let msg = self.msgs.get(&ch).and_then(|l| l.iter().find(|x| x.id == menu.msg))
            .map(|x| (x.author.clone(), x.raw_text.clone(), x.text.clone(), x.reactions.clone()));
        let Some((author, raw, text, reactions)) = msg else { self.menu = None; return };
        let id: i32 = menu.msg.parse().unwrap_or(0);
        let Some(item) = menu.items.get(menu.sel).cloned() else { return };
        match item {
            MItem::Reply => {
                self.editing = None;
                self.reply_to = Some((id, format!("{author}: {}", text.replace('\n', " "))));
                self.focus_input = true;
                self.menu = None;
            }
            MItem::Edit => {
                self.reply_to = None;
                self.editing = Some(id);
                self.input = raw;
                self.cursor = self.input_len();
                self.focus_input = true;
                self.menu = None;
            }
            MItem::React => {
                menu.items = REACTIONS.iter().map(|e| MItem::Emoji(e)).collect();
                menu.sel = 0;
                menu.confirm = false;
            }
            MItem::Emoji(e) => {
                // tap the same one again to take it back, like Telegram
                let had = reactions.iter().any(|(x, _, mine)| *mine && x == e);
                if let Some(pref) = self.pref_of(&ch) { let _ = self.cmd.send(Cmd::React(pref, id, (!had).then(|| e.to_string()))); }
                if let Some(msg) = self.msgs.get_mut(&ch).and_then(|l| l.iter_mut().find(|x| x.id == id.to_string())) {
                    let list = &mut msg.reactions;
                    for r in list.iter_mut() { if r.2 { r.1 -= 1; r.2 = false; } }
                    if !had {
                        match list.iter_mut().find(|r| r.0 == e) { Some(r) => { r.1 += 1; r.2 = true; } None => list.push((e.to_string(), 1, true)) }
                    }
                    list.retain(|r| r.1 > 0);
                }
                self.menu = None;
            }
            MItem::Copy => {
                let ok = std::process::Command::new("wl-copy").arg("--").arg(if raw.is_empty() { &text } else { &raw })
                    .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
                    .status().is_ok_and(|s| s.success());
                self.status = if ok { "copied".into() } else { "couldn't copy (wl-copy)".into() };
                self.menu = None;
            }
            MItem::Delete => {
                if !menu.confirm { menu.confirm = true; return; }
                if let Some(pref) = self.pref_of(&ch) { let _ = self.cmd.send(Cmd::Delete(ch, pref, id)); }
                self.menu = None;
            }
            MItem::DeleteChat | MItem::DeleteBoth | MItem::Leave(_) => {} // handled above
        }
    }

    fn menu_labels(menu: &Menu) -> Vec<String> {
        menu.items.iter().map(|it| match it {
            MItem::Reply => "Reply".into(),
            MItem::Edit => "Edit".into(),
            MItem::React => "React  ›".into(),
            MItem::Copy => "Copy Text".into(),
            MItem::Delete if menu.confirm => "Delete? click again".into(),
            MItem::Delete => "Delete".into(),
            MItem::Emoji(e) => e.to_string(),
            MItem::DeleteChat if menu.confirm => "Delete chat? click again".into(),
            MItem::DeleteChat => "Delete chat".into(),
            MItem::DeleteBoth if menu.confirm => "Delete for both? click again".into(),
            MItem::DeleteBoth => "Delete for both".into(),
            MItem::Leave(k) if menu.confirm => format!("Leave {k}? click again"),
            MItem::Leave(k) => format!("Leave {k}"),
        }).collect()
    }

    /// where the menu sits: at the mouse, flipped to stay on screen
    fn menu_rect(menu: &Menu, area: Rect) -> Rect {
        let labels = Self::menu_labels(menu);
        let w = (labels.iter().map(|l| l.width()).max().unwrap_or(8) + 4) as u16;
        let h = labels.len() as u16 + 2;
        let x = if menu.x + w > area.right() { menu.x.saturating_sub(w) } else { menu.x };
        let y = if menu.y + h > area.bottom() { menu.y.saturating_sub(h) } else { menu.y };
        Rect { x, y, width: w.min(area.width), height: h.min(area.height) }
    }

    fn draw_menu(&mut self, f: &mut Frame, grey: Style) {
        let area = f.area();
        let Some(menu) = self.menu.as_ref() else { return };
        let labels = Self::menu_labels(menu);
        let rect = Self::menu_rect(menu, area);
        let w = rect.width;
        f.render_widget(ratatui::widgets::Clear, rect);
        let lines: Vec<Line> = labels.iter().enumerate().map(|(i, l)| {
            let text = format!(" {l:<width$} ", width = w as usize - 4);
            let danger = matches!(menu.items.get(i), Some(MItem::Delete | MItem::DeleteChat | MItem::DeleteBoth | MItem::Leave(_)));
            let st = if i == menu.sel { Style::new().add_modifier(Modifier::REVERSED) }
                else if danger { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
            Line::styled(text, st)
        }).collect();
        f.render_widget(Paragraph::new(lines).block(Block::bordered().border_style(grey)), rect);
        if let Some(m) = self.menu.as_mut() { m.rect = rect; }
    }

    fn open_profile(&mut self, key: String, peer: Peer, name: String) {
        let seed = seed_of(&key, &name);
        let big = key.replacen("av:", "avbig:", 1);
        if !self.imgs.contains_key(&big) {
            self.imgs.insert(big.clone(), None);
            let _ = self.cmd.send(Cmd::BigAvatar(big, peer.clone()));
        }
        let _ = self.cmd.send(Cmd::Profile(key.clone(), peer));
        self.profile = Some(Profile { key, name, seed, info: None, sel: 0, rect: Rect::default(), hits: vec![] });
    }

    fn profile_activate(&mut self) {
        let Some(p) = self.profile.take() else { return };
        if p.sel == 1 { return; }
        let Some((id, name, pref)) = p.info.and_then(|i| i.open) else { return };
        if !self.all_chats().any(|c| c.id == id) {
            // not in the chat list yet (never talked): add it to the top of DMs
            self.dms.insert(0, Chan { id: id.clone(), name: name.clone(), pref });
        }
        self.dms_open = true;
        for g in self.guilds.iter_mut() { if g.chans.iter().any(|c| c.id == id) { g.open = true; } }
        self.restore_sel(Some(id.clone()));
        self.open_channel(id, name);
    }

    fn profile_key(&mut self, k: KeyEvent) {
        let Some(p) = self.profile.as_mut() else { return };
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => self.profile = None,
            KeyCode::Enter => self.profile_activate(),
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => p.sel ^= 1,
            _ => {}
        }
    }

    fn popup_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let Some(p) = self.popup.as_mut() else { return };
        match k.code {
            KeyCode::Esc => self.popup = None,
            KeyCode::Enter => self.popup_activate(),
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => p.sel ^= 1,
            KeyCode::Backspace if p.entering => { p.text.pop(); }
            KeyCode::Char('u') if ctrl && p.entering => p.text.clear(),
            KeyCode::Char('v') if ctrl && p.entering => {
                if let Ok(o) = std::process::Command::new("wl-paste").arg("--no-newline").output() {
                    p.text.push_str(String::from_utf8_lossy(&o.stdout).trim());
                }
            }
            KeyCode::Char(c) if !ctrl && p.entering => p.text.push(c),
            _ => {}
        }
    }

    fn pending_img(&mut self, im: &Img) {
        self.loading_imgs.insert(im.src.clone());
        let _ = self.cmd.send(Cmd::Img(im.src.clone(), im.dl.clone()));
    }

    fn open_image(&mut self, src: &str) {
        self.viewer = Some(src.to_string());
        // make sure there's something to show: the picture, and the video file for videos
        if !self.imgs.contains_key(src) {
            if let Some(dl) = self.dls.get(src).cloned() {
                self.imgs.insert(src.to_string(), None);
                self.loading_imgs.insert(src.to_string());
                let _ = self.cmd.send(Cmd::Img(src.to_string(), dl));
            }
        }
        if let Some(v) = self.vdls.get(src).cloned() { self.want_video(src, v, true); }
    }

    /// every picture/video in the open chat, oldest first (for ←/→ in the viewer)
    fn chat_media(&self) -> Vec<String> {
        let Some(cur) = &self.current else { return vec![] };
        self.msgs.get(cur).map(|l| l.iter().flat_map(|m| m.images.iter().map(|i| i.src.clone())).collect()).unwrap_or_default()
    }

    fn viewer_key(&mut self, k: KeyEvent) {
        let Some(src) = self.viewer.clone() else { return };
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => self.viewer = None,
            KeyCode::Char('o') => self.open_external(&src),
            KeyCode::Left | KeyCode::Right | KeyCode::Char('h') | KeyCode::Char('l') => {
                let all = self.chat_media();
                if let Some(i) = all.iter().position(|x| *x == src) {
                    let back = matches!(k.code, KeyCode::Left | KeyCode::Char('h'));
                    let j = if back { i.checked_sub(1) } else { (i + 1 < all.len()).then_some(i + 1) };
                    if let Some(j) = j { let next = all[j].clone(); self.open_image(&next); }
                }
            }
            _ => {}
        }
    }

    fn draw_viewer(&mut self, f: &mut Frame, grey: Style, bold: Style) {
        let Some(src) = self.viewer.clone() else { return };
        let area = f.area();
        let rect = Rect {
            x: area.x + area.width / 20, y: area.y + area.height / 20,
            width: area.width - area.width / 10, height: area.height - area.height / 10,
        };
        f.render_widget(ratatui::widgets::Clear, rect);
        let all = self.chat_media();
        let pos = all.iter().position(|x| *x == src).map(|i| format!(" {}/{} ", i + 1, all.len())).unwrap_or_default();
        let block = Block::bordered().border_style(grey).title(Span::styled(pos, bold));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        let foot = Rect { y: inner.bottom().saturating_sub(1), height: 1, ..inner };
        f.render_widget(Paragraph::new(Line::styled("esc close · ←/→ previous/next · o open in another app", grey).centered()), foot);
        let room = Rect { height: inner.height.saturating_sub(2), ..inner };
        // fit the picture into the room, keep its shape, center it
        let fs = self.picker.font_size();
        let (fw, fh) = (fs.width.max(1) as f64, fs.height.max(1) as f64);
        let (pw, ph) = match self.imgs.get(&src) {
            Some(Some(img)) => (img.width() as f64, img.height() as f64),
            _ => {
                let msg = if self.loading_imgs.contains(&src) { "loading…" } else { "can't show this one" };
                f.render_widget(Paragraph::new(Line::styled(msg, grey).centered()), Rect { y: room.y + room.height / 2, height: 1, ..room });
                return;
            }
        };
        let sc = ((room.width as f64 * fw) / pw).min((room.height as f64 * fh) / ph);
        let (c, r) = (((pw * sc / fw).floor() as u16).clamp(1, room.width), ((ph * sc / fh).floor() as u16).clamp(1, room.height));
        let at = Rect { x: room.x + (room.width - c) / 2, y: room.y + (room.height - r) / 2, width: c, height: r };
        // videos play here too, bigger
        let vkey = format!("view:{src}");
        if let Some(Some(path)) = self.videos.get(&src).cloned() {
            if !self.players.contains_key(&vkey) && self.prefs.autoplay {
                let even = |x: f64| ((x as u32) / 2 * 2).max(2);
                if let Some(p) = Player::start(&path, even(c as f64 * fw), even(r as f64 * fh), Some((self.picker.clone(), c, r))) { self.players.insert(vkey.clone(), p); }
            }
        }
        if let Some(p) = self.players.get_mut(&vkey) {
            let (seq, frame) = p.frame.lock().map(|f| (f.0, f.1.clone())).unwrap_or((0, None));
            if frame.is_some() && p.seen != (seq, 0, r) {
                if let Ok(full) = p.full.lock() { if full.is_some() { p.proto = full.clone(); } }
                p.seen = (seq, 0, r);
            }
            if let Some(pr) = &p.proto { f.render_widget(Image::new(pr), at); return; }
        }
        let key = (format!("{src}#view"), c, r);
        if !self.protos.contains_key(&key) {
            let proto = self.imgs.get(&src).and_then(|o| o.clone()).and_then(|img| self.picker.new_protocol(img, Size::new(c, r), Resize::Fit(None)).ok());
            self.protos.insert(key.clone(), proto);
        }
        if let Some(Some(p)) = self.protos.get(&key) { f.render_widget(Image::new(p), at); }
    }

    fn open_external(&mut self, src: &str) {
        if let Some(Some(path)) = self.videos.get(src) {
            let player = if std::process::Command::new("sh").args(["-c", "command -v mpv"]).output().is_ok_and(|o| o.status.success()) { "mpv" } else { "xdg-open" };
            let _ = std::process::Command::new(player).arg(path)
                .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
            self.status = "opened video".into();
            return;
        }
        if let Some(v) = self.vdls.get(src).cloned() { self.status = "opening video…".into(); let _ = self.cmd.send(Cmd::OpenImg(src.to_string(), v)); return; }
        match self.dls.get(src).cloned() {
            Some(dl) => { self.status = "opening image…".into(); let _ = self.cmd.send(Cmd::OpenImg(src.to_string(), dl)); }
            None => self.status = "image not available".into(),
        }
    }

    fn open_last_image(&mut self) {
        let img = self.img_hits.iter().max_by_key(|h| h.0.y).cloned();
        let card = self.card_hits.iter().max_by_key(|h| h.0.y).cloned();
        match (img, card) {
            (Some(i), Some(c)) if c.0.y > i.0.y => self.open_join_popup(Some(c.1)),
            (Some(i), _) => self.open_image(&i.1),
            (None, Some(c)) => self.open_join_popup(Some(c.1)),
            (None, None) => self.status = "no image or invite on screen".into(),
        }
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        let inside = |r: Rect| m.column >= r.x && m.column < r.x + r.width && m.row >= r.y && m.row < r.y + r.height;
        if self.panel_open() {
            let hit = self.panel_hits.iter().position(|h| inside(h.0));
            match (m.kind, hit) {
                (MouseEventKind::Moved, Some(i)) => self.call_sel = i,
                (MouseEventKind::Down(MouseButton::Left), Some(i)) => { let a = self.panel_hits[i].1; self.panel_press(a); }
                _ => {}
            }
            return;
        }
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            if let Some(a) = self.call_hits.iter().find(|h| inside(h.0)).map(|h| h.1) { self.call_action(a); return; }
        }
        if self.viewer.is_some() {
            // any click closes it, like Discord
            if let MouseEventKind::Down(_) = m.kind { self.viewer = None; }
            if let MouseEventKind::ScrollUp = m.kind { self.viewer_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)); }
            if let MouseEventKind::ScrollDown = m.kind { self.viewer_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)); }
            return;
        }
        if let Some(menu) = &self.menu {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) if inside(menu.rect) => {
                    let i = (m.row.saturating_sub(menu.rect.y + 1)) as usize;
                    if i < menu.items.len() {
                        if let Some(mm) = self.menu.as_mut() { mm.sel = i; }
                        self.menu_activate();
                    }
                }
                MouseEventKind::Down(_) => self.menu = None,
                MouseEventKind::Moved | MouseEventKind::Drag(_) if inside(menu.rect) => {
                    let i = m.row.saturating_sub(menu.rect.y + 1) as usize;
                    if let Some(mm) = self.menu.as_mut() {
                        if i < mm.items.len() && mm.sel != i { mm.sel = i; mm.confirm = false; }
                    }
                }
                MouseEventKind::ScrollUp => self.menu_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
                MouseEventKind::ScrollDown => self.menu_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                _ => {}
            }
            return;
        }
        if let (MouseEventKind::Down(MouseButton::Right), None, None, None) = (m.kind, &self.popup, &self.profile, &self.settings) {
            if inside(self.side) {
                // right-click a chat in the list → Delete / Leave, like Telegram
                let i = self.off + (m.row - self.side.y) as usize;
                let hit = match self.rows().get(i) {
                    Some(&Row::Dm(d)) => Some((self.dms[d].id.clone(), vec![MItem::DeleteChat, MItem::DeleteBoth])),
                    Some(&Row::Chan(g, c)) => {
                        let kind = if self.guilds[g].id == "channels" { "channel" } else { "group" };
                        Some((self.guilds[g].chans[c].id.clone(), vec![MItem::Leave(kind)]))
                    }
                    _ => None,
                };
                if let Some((id, items)) = hit {
                    self.sel = i;
                    self.menu = Some(Menu { x: m.column, y: m.row, msg: id, sel: 0, confirm: false, rect: Rect::default(), items });
                }
                return;
            }
            if let Some(id) = self.msg_hits.iter().find(|h| inside(h.0)).map(|h| h.1.clone()) {
                let mine = self.current.as_ref().and_then(|c| self.msgs.get(c)).and_then(|l| l.iter().find(|x| x.id == id)).is_some_and(|x| x.out);
                let mut items = vec![MItem::Reply];
                if mine { items.push(MItem::Edit); }
                items.extend([MItem::React, MItem::Copy, MItem::Delete]);
                self.menu = Some(Menu { x: m.column, y: m.row, msg: id, sel: 0, confirm: false, rect: Rect::default(), items });
            }
            return;
        }
        if let Some(s) = &self.settings {
            if let MouseEventKind::Down(MouseButton::Left) = m.kind {
                match s.hits.iter().find(|h| inside(h.0)).map(|h| h.1) {
                    Some(i) => { if let Some(s) = self.settings.as_mut() { s.sel = i; } self.settings_activate(); }
                    None if !inside(s.rect) => self.settings = None,
                    None => {}
                }
            }
            if let MouseEventKind::Moved = m.kind {
                if let Some(st) = self.settings.as_mut() {
                    if let Some(i) = st.hits.iter().find(|h| inside(h.0)).map(|h| h.1) {
                        if st.edit.is_none() && st.sel != i { st.sel = i; st.confirm = None; st.msg.clear(); }
                    }
                }
            }
            if let (MouseEventKind::ScrollUp, Some(s)) = (m.kind, self.settings.as_mut()) { s.sel = s.sel.saturating_sub(1); }
            if let (MouseEventKind::ScrollDown, Some(s)) = (m.kind, self.settings.as_mut()) { s.sel += 1; }
            return;
        }
        if let (MouseEventKind::Down(MouseButton::Left), true) = (m.kind, inside(self.settings_row)) {
            self.open_settings();
            return;
        }
        if let Some(p) = &self.profile {
            if let MouseEventKind::Down(MouseButton::Left) = m.kind {
                match p.hits.iter().find(|h| inside(h.0)).map(|h| h.1) {
                    Some(i) => { if let Some(p) = self.profile.as_mut() { p.sel = i; } self.profile_activate(); }
                    None if !inside(p.rect) => self.profile = None,
                    None => {}
                }
            }
            if let MouseEventKind::Moved = m.kind {
                if let Some(pp) = self.profile.as_mut() {
                    if let Some(i) = pp.hits.iter().find(|h| inside(h.0)).map(|h| h.1) { pp.sel = i; }
                }
            }
            return;
        }
        if let (MouseEventKind::Down(MouseButton::Left), None) = (m.kind, &self.popup) {
            if let Some((_, key, peer, name)) = self.person_hits.iter().find(|h| inside(h.0)).cloned() {
                self.open_profile(key, peer, name);
                return;
            }
        }
        if let Some(p) = &self.popup {
            if let MouseEventKind::Down(MouseButton::Left) = m.kind {
                match self.popup_hits.iter().find(|h| inside(h.0)).map(|h| h.1) {
                    Some(i) => { if let Some(p) = self.popup.as_mut() { p.sel = i; } self.popup_activate(); }
                    None if !inside(p.rect) => self.popup = None,
                    None => {}
                }
            }
            if let MouseEventKind::Moved = m.kind {
                if let Some(i) = self.popup_hits.iter().find(|h| inside(h.0)).map(|h| h.1) {
                    if let Some(p) = self.popup.as_mut() { p.sel = i; }
                }
            }
            return;
        }
        if let MouseEventKind::Moved = m.kind { self.plus_hover = inside(self.plus_rect); }
        if let (MouseEventKind::Down(MouseButton::Left), true) = (m.kind, inside(self.plus_rect)) {
            self.pick_file();
            return;
        }
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            if let Some(v) = self.voice_hits.iter().find(|h| inside(h.0)).map(|h| h.1.clone()) { self.toggle_voice(&v); return; }
            if let Some(c) = self.card_hits.iter().find(|h| inside(h.0)).map(|h| h.1.clone()) { self.open_join_popup(Some(c)); return; }
            if let Some(u) = self.img_hits.iter().find(|h| inside(h.0)).map(|h| h.1.clone()) { self.open_image(&u); return; }
        }
        let n = self.rows().len();
        match m.kind {
            MouseEventKind::ScrollUp if inside(self.side) => self.sel = self.sel.saturating_sub(1),
            MouseEventKind::ScrollDown if inside(self.side) => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            MouseEventKind::ScrollUp => self.scroll += 3,
            MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_sub(3),
            MouseEventKind::Down(MouseButton::Left) if inside(self.side) => {
                let i = self.off + (m.row - self.side.y) as usize;
                if i < n.saturating_sub(1) {
                    self.sel = i;
                    self.focus_input = false;
                    self.activate();
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.current.is_some() => self.focus_input = true,
            _ => {}
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => { self.quit = true; return; }
            KeyCode::Char('g') if ctrl && self.call.is_some() && !self.ringing() => { self.call_open = !self.call_open; return; }
            _ if self.panel_open() => { self.call_key(k); return; }
            _ if self.viewer.is_some() => { self.viewer_key(k); return; }
            _ if self.menu.is_some() => { self.menu_key(k); return; }
            _ if self.settings.is_some() => { self.settings_key(k); return; }
            _ if self.profile.is_some() => { self.profile_key(k); return; }
            _ if self.popup.is_some() => { self.popup_key(k); return; }
            KeyCode::PageUp => { self.scroll += 10; return; }
            KeyCode::PageDown => { self.scroll = self.scroll.saturating_sub(10); return; }
            _ => {}
        }
        if self.focus_input {
            match k.code {
                KeyCode::Esc if self.reply_to.is_some() => self.reply_to = None,
                KeyCode::Esc if self.editing.is_some() => { self.editing = None; self.input.clear(); self.cursor = 0; }
                // Shift+Enter / Alt+Enter: new line
                KeyCode::Enter if k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => { self.ins("\n"); }
                KeyCode::Char('j') if ctrl => { self.ins("\n"); }
                KeyCode::Char('f') if ctrl => self.pick_file(),
                KeyCode::Esc | KeyCode::Tab => self.focus_input = false,
                KeyCode::Left if ctrl => self.cursor = self.word_left(),
                KeyCode::Right if ctrl => self.cursor = self.word_right(),
                KeyCode::Left => { if self.cursor > 0 { self.cursor -= 1; } else { self.focus_input = false; } }
                KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input_len()),
                KeyCode::Char('a') if ctrl => self.cursor = 0,
                KeyCode::Char('e') if ctrl => self.cursor = self.input_len(),
                KeyCode::Delete => { if self.cursor < self.input_len() { let c = self.cursor; self.delete_range(c, c + 1); } }
                KeyCode::Up => self.scroll += 1,
                KeyCode::Down => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::End => self.scroll = 0,
                KeyCode::Char('o') if ctrl => self.open_last_image(),
                KeyCode::Home => self.scroll = usize::MAX / 2,
                KeyCode::Enter if self.editing.is_some() => {
                    let text = self.input.trim().to_string();
                    let (Some(id), Some(ch)) = (self.editing.take(), self.current.clone()) else { return };
                    if text.is_empty() { return; }
                    if let Some(pref) = self.pref_of(&ch) { let _ = self.cmd.send(Cmd::Edit(ch.clone(), pref, id, text.clone())); }
                    if let Some(msg) = self.msgs.get_mut(&ch).and_then(|l| l.iter_mut().find(|x| x.id == id.to_string())) {
                        msg.text = text.clone();
                        msg.raw_text = text;
                        msg.edited = true;
                    }
                    self.input.clear();
                    self.cursor = 0;
                }
                KeyCode::Enter => {
                    let text = self.input.trim().to_string();
                    if text.is_empty() && self.attach.is_none() { return; }
                    match &self.current {
                        Some(ch) => {
                            let Some(pref) = self.pref_of(ch) else { return };
                            let reply = self.reply_to.take().map(|r| r.0);
                            let _ = self.cmd.send(Cmd::Send(ch.clone(), pref, text, self.attach.take(), reply));
                            self.input.clear();
                            self.cursor = 0;
                            self.scroll = 0;
                        }
                        None => self.status = "open a channel first".into(),
                    }
                }
                KeyCode::Backspace => {
                    if self.cursor > 0 { let c = self.cursor; self.delete_range(c - 1, c); }
                    else if self.input.is_empty() { self.attach = None; }
                }
                KeyCode::Char('v') if ctrl => self.paste_clipboard(),
                KeyCode::Char('x') if ctrl => { self.attach = None; self.status = "attachment removed".into(); }
                KeyCode::Char('u') if ctrl => { let c = self.cursor; self.delete_range(0, c); }
                KeyCode::Char('w') if ctrl => { let (a, b) = (self.word_left(), self.cursor); self.delete_range(a, b); }
                KeyCode::Char(c) if !ctrl => { let mut b = [0u8; 4]; self.ins(c.encode_utf8(&mut b)); self.send_typing(); }
                _ => {}
            }
            return;
        }
        let n = self.rows().len();
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('s') => self.open_settings(),
            KeyCode::Char('f') => self.pick_file(),
            KeyCode::Esc => self.fold(),
            KeyCode::Char('+') | KeyCode::Char('J') => self.open_join_popup(None),
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.sel = 0,
            KeyCode::Char('G') | KeyCode::End => self.sel = n.saturating_sub(1),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.activate(),
            KeyCode::Left | KeyCode::Char('h') => self.fold(),
            KeyCode::Tab | KeyCode::Char('i') => self.focus_input = true,
            KeyCode::Char('o') => self.open_last_image(),
            KeyCode::Char('r') => if let Some(c) = self.current.clone() {
                if let Some(pref) = self.pref_of(&c) { let _ = self.cmd.send(Cmd::Fetch(c, pref)); }
                let _ = self.cmd.send(Cmd::Dialogs);
            },
            _ => {}
        }
    }

    // ───────────────────────────── drawing ─────────────────────────────

    fn draw(&mut self, f: &mut Frame) {
        let grey = Style::new().fg(Color::Indexed(244));
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let area = f.area();
        let outer = Block::bordered()
            .border_style(grey)
            .title(Span::styled(" Telegram ", bold))
            .title_bottom(Line::styled(self.err.as_ref().filter(|e| e.1.elapsed() < Duration::from_secs(6)).map(|e| format!(" {} ", e.0)).unwrap_or_default(), grey).left_aligned())
;
        let inner = outer.inner(area);
        f.render_widget(outer, area);
        let [side, sep, main] = Layout::horizontal([
            Constraint::Length(SIDEBAR.min(inner.width / 2)), Constraint::Length(1), Constraint::Min(1),
        ]).areas(inner);
        f.render_widget(Paragraph::new(vec![Line::raw("│"); sep.height as usize]).style(grey), sep);
        self.draw_sidebar(f, side, grey, bold);
        self.draw_main(f, main, grey, bold);
        {
            let buf = f.buffer_mut();
            let mut put = |x: u16, y: u16, sym: &str| {
                if x < area.right() && y < area.bottom() { buf[(x, y)].set_symbol(sym).set_style(grey); }
            };
            put(sep.x, area.y, "┬");
            put(sep.x, area.bottom().saturating_sub(1), "┴");
            let (side_y, main_ys) = self.rule_ys.clone();
            if let Some(y) = side_y {
                put(area.x, y, "├");
                put(sep.x, y, if main_ys.contains(&y) { "┼" } else { "┤" });
            }
            for y in main_ys {
                if Some(y) != side_y { put(sep.x, y, "├"); }
                put(area.right().saturating_sub(1), y, "┤");
            }
        }
        // the call panel is always on top: nothing else (pictures paint over text) is drawn under it
        if self.panel_open() {
            self.draw_call_panel(f, grey, bold);
        } else {
            if self.popup.is_some() { self.draw_popup(f, grey, bold); }
            if self.profile.is_some() { self.draw_profile(f, grey, bold); }
            if self.settings.is_some() { self.draw_settings(f, grey, bold); }
            if self.menu.is_some() { self.draw_menu(f, grey); }
            if self.viewer.is_some() { self.draw_viewer(f, grey, bold); }
        }
    }

    // placeholder picture like Telegram's: colored gradient circle with white initials
    fn placeholder(&mut self, seed: i64, name: &str) -> Option<String> {
        let ini = initials(name);
        let key = format!("ph:{}:{ini}", seed.rem_euclid(7));
        if !self.imgs.contains_key(&key) {
            let img = placeholder_image(seed, &ini);
            img.as_ref()?;
            self.imgs.insert(key.clone(), img);
        }
        matches!(self.imgs.get(&key), Some(Some(_))).then_some(key)
    }

    fn draw_profile(&mut self, f: &mut Frame, grey: Style, bold: Style) {
        let area = f.area();
        let Some(p) = self.profile.as_ref() else { return };
        let (key, name, seed, sel) = (p.key.clone(), p.name.clone(), p.seed, p.sel);
        let fs = self.picker.font_size();
        let (fw, fh) = (fs.width.max(1) as f64, fs.height.max(1) as f64);
        let pw = 50.min(area.width.saturating_sub(4));
        let iw = pw.saturating_sub(6) as usize;
        let (av_r, av_c) = (6u16, ((6.0 * fh / fw).round() as u16).clamp(6, 20));
        // body: name, status, blank, then value/label pairs
        let mut lines: Vec<Line> = vec![];
        let center = |t: String, st: Style| Line::styled(format!("{:^w$}", trunc(&t, iw), w = pw.saturating_sub(2) as usize), st);
        lines.push(center(name.clone(), bold));
        let (status, rows, is_user, can_open) = match &p.info {
            Some(i) => (i.status.clone(), i.rows.clone(), i.is_user, i.open.is_some()),
            None => ("loading…".into(), vec![], true, false),
        };
        lines.push(center(status, grey));
        if !rows.is_empty() { lines.push(Line::raw("")); }
        for (value, label) in &rows {
            for l in wrap(value, iw) { lines.push(Line::raw(format!("  {l}"))); }
            lines.push(Line::styled(format!("  {label}"), grey));
            lines.push(Line::raw(""));
        }
        if rows.is_empty() { lines.push(Line::raw("")); }
        let ph = (av_r as usize + 2 + lines.len() + 2).min(area.height.saturating_sub(2) as usize) as u16;
        let rect = Rect { x: area.x + (area.width - pw) / 2, y: area.y + (area.height.saturating_sub(ph)) / 2, width: pw, height: ph };
        f.render_widget(ratatui::widgets::Clear, rect);
        let title = if is_user { " Info " } else { " Group info " };
        let block = Block::bordered().border_style(grey).title(Span::styled(title, bold));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        // big round picture, centered
        let av_rect = Rect { x: inner.x + inner.width.saturating_sub(av_c) / 2, y: inner.y + 1, width: av_c.min(inner.width), height: av_r };
        let big = key.replacen("av:", "avbig:", 1);
        let small = key.clone();
        let pic = if matches!(self.imgs.get(&big), Some(Some(_))) { Some(big) }
            else if matches!(self.imgs.get(&small), Some(Some(_))) { Some(small) }
            else { self.placeholder(seed, &name) };
        let text_area = Rect { y: inner.y + av_r + 2, height: inner.height.saturating_sub(av_r + 3), ..inner };
        f.render_widget(Paragraph::new(lines), text_area);
        // buttons
        let primary = if is_user { "  Message  " } else { "  Open  " };
        let cancel = "  Close  ";
        let sel_st = Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let (st_p, st_c) = if sel == 0 && can_open { (sel_st, grey) } else if sel == 0 { (grey, grey) } else { (grey, sel_st) };
        let total = (cancel.width() + 2 + if can_open { primary.width() } else { 0 }) as u16;
        let bx = inner.x + inner.width.saturating_sub(total + 1);
        let by = inner.y + inner.height.saturating_sub(1);
        let mut spans = vec![Span::styled(cancel, st_c)];
        let mut hits = vec![(Rect { x: bx, y: by, width: cancel.width() as u16, height: 1 }, 1)];
        if can_open {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(primary, st_p));
            hits.push((Rect { x: bx + cancel.width() as u16 + 2, y: by, width: primary.width() as u16, height: 1 }, 0));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), Rect { x: bx, y: by, width: total, height: 1 });
        if let Some(pk) = pic {
            let k = (pk.clone(), av_rect.width, av_rect.height);
            if !self.protos.contains_key(&k) {
                let proto = self.imgs.get(&pk).and_then(|o| o.clone())
                    .and_then(|img| self.picker.new_protocol(img, Size::new(k.1, k.2), Resize::Fit(None)).ok());
                self.protos.insert(k.clone(), proto);
            }
            if let Some(Some(proto)) = self.protos.get(&k) { f.render_widget(Image::new(proto), av_rect); }
        }
        if let Some(p) = self.profile.as_mut() {
            p.rect = rect;
            p.hits = hits;
            if !can_open { p.sel = 1; }
        }
    }

    fn draw_popup(&mut self, f: &mut Frame, grey: Style, bold: Style) {
        let area = f.area();
        let Some(p) = self.popup.as_ref() else { return };
        let pw = 52.min(area.width.saturating_sub(4));
        let ph = (9 + wrap(&p.msg, 52usize.min(area.width as usize).saturating_sub(10)).len() as u16).min(area.height.saturating_sub(2));
        let rect = Rect { x: area.x + (area.width - pw) / 2, y: area.y + (area.height - ph) / 2, width: pw, height: ph };
        f.render_widget(ratatui::widgets::Clear, rect);
        let block = Block::bordered().border_style(grey).title(Span::styled(" Join a group or channel ", bold));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        let iw = inner.width.saturating_sub(4) as usize;
        let mut lines: Vec<Line> = vec![Line::raw("")];
        let mut cursor = None;
        let primary;
        if p.entering {
            lines.push(Line::styled("  Paste an invite link", grey));
            let mut shown = p.text.as_str();
            while shown.width() > iw.saturating_sub(2) { let mut c = shown.chars(); c.next(); shown = c.as_str(); }
            let pad = iw.saturating_sub(2 + shown.width());
            lines.push(Line::from(vec![Span::raw("  "), Span::styled(format!("› {shown}{}", " ".repeat(pad)), Style::new().add_modifier(Modifier::UNDERLINED))]));
            lines.push(Line::styled("  e.g. t.me/+AbCdEf… or t.me/somegroup", grey));
            cursor = Some((inner.x + 4 + shown.width() as u16, inner.y + 2));
            primary = "Look up";
        } else {
            let kind = match self.invites.get(&p.code) { Some(Inv::Ok { kind, .. }) => kind.clone(), _ => "GROUP".into() };
            lines.push(Line::styled(format!("  YOU'VE BEEN INVITED TO JOIN A {kind}"), grey));
            match self.invites.get(&p.code) {
                Some(Inv::Ok { name, members, online, gid, .. }) => {
                    lines.push(Line::styled(format!("  {}", trunc(name, iw)), bold));
                    lines.push(Line::styled(format!("  {}", counts(*online, *members)), grey));
                    primary = if self.is_member(gid) { "Open" } else { "Join" };
                }
                Some(Inv::Bad) | Some(Inv::Skip) => {
                    lines.push(Line::styled("  Invalid invite", bold));
                    lines.push(Line::styled("  It may have expired, or you might not have permission to join.", grey));
                    primary = "OK";
                }
                _ => {
                    lines.push(Line::styled("  loading invite…", bold));
                    lines.push(Line::raw(""));
                    primary = "Join";
                }
            }
        }
        lines.push(Line::raw(""));
        for l in wrap(&p.msg, iw) { lines.push(Line::styled(format!("  {l}"), grey)); }
        // buttons, right aligned: [ Cancel ]  [ Join ]
        let b_primary = format!("  {primary}  ");
        let b_cancel = "  Cancel  ".to_string();
        let total = b_cancel.width() + 2 + b_primary.width();
        let x0 = inner.width.saturating_sub(total as u16 + 2);
        let row = inner.height.saturating_sub(1);
        while lines.len() < row as usize { lines.push(Line::raw("")); }
        let sel_st = Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let (st_p, st_c) = if p.sel == 0 { (sel_st, grey) } else { (grey, sel_st) };
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(x0 as usize)), Span::styled(b_cancel.clone(), st_c), Span::raw("  "), Span::styled(b_primary.clone(), st_p),
        ]));
        f.render_widget(Paragraph::new(lines), inner);
        let by = inner.y + row;
        let cx = inner.x + x0;
        let px = cx + b_cancel.width() as u16 + 2;
        self.popup_hits = vec![
            (Rect { x: cx, y: by, width: b_cancel.width() as u16, height: 1 }, 1),
            (Rect { x: px, y: by, width: b_primary.width() as u16, height: 1 }, 0),
        ];
        if let Some(c) = cursor { f.set_cursor_position(c); }
        if let Some(p) = self.popup.as_mut() { p.rect = rect; }
    }

    fn draw_sidebar(&mut self, f: &mut Frame, full: Rect, grey: Style, bold: Style) {
        // last two lines: a rule and the pinned Settings row
        let area = Rect { height: full.height.saturating_sub(2), ..full };
        self.side = area;
        let mut rows = self.rows();
        let settings_i = rows.len() - 1;
        rows.pop();
        let h = (area.height as usize).max(1);
        let sel_list = self.sel.min(settings_i.saturating_sub(1));
        if sel_list < self.off { self.off = sel_list; }
        if sel_list >= self.off + h { self.off = sel_list + 1 - h; }
        let w = area.width as usize;
        let mut lines = vec![];
        for (i, &r) in rows.iter().enumerate().skip(self.off).take(h) {
            let (text, mut st) = match r {
                Row::DmHeader => (format!("{} Direct Messages", if self.dms_open { "▾" } else { "▸" }), bold),
                Row::Join => ("+ Join a group".to_string(), grey),
                Row::Settings => (String::new(), grey),
                Row::Dm(d) => {
                    let c = &self.dms[d];
                    let un = self.unread.contains(&c.id);
                    (format!("  {}{}", if un { "• " } else { "  " }, c.name), if un { bold } else { Style::new() })
                }
                Row::Guild(g) => {
                    let gu = &self.guilds[g];
                    let un = gu.chans.iter().any(|c| self.unread.contains(&c.id));
                    (format!("{} {}{}", if gu.open { "▾" } else { "▸" }, gu.name, if un { " •" } else { "" }), bold)
                }
                Row::Chan(g, c) => {
                    let ch = &self.guilds[g].chans[c];
                    let un = self.unread.contains(&ch.id);
                    (format!("  {}{}", if un { "• " } else { "  " }, ch.name), if un { bold } else { grey })
                }
            };
            if self.current.as_deref() == Some(self.row_key(r).as_str()) { st = st.add_modifier(Modifier::BOLD).fg(Color::Reset); }
            let mut text = trunc(&text, w);
            text.push_str(&" ".repeat(w.saturating_sub(text.width())));
            if i == self.sel {
                st = if self.focus_input { st.add_modifier(Modifier::UNDERLINED) } else { Style::new().add_modifier(Modifier::REVERSED) };
            }
            lines.push(Line::styled(text, st));
        }
        f.render_widget(Paragraph::new(lines), area);
        if full.height >= 3 {
            let w = full.width as usize;
            let rule_y = full.y + full.height - 2;
            self.rule_ys.0 = Some(rule_y);
            f.render_widget(Paragraph::new("─".repeat(w)).style(grey), Rect { y: rule_y, height: 1, ..full });
            let row = Rect { y: rule_y + 1, height: 1, ..full };
            self.settings_row = row;
            let text = format!("{:w$}", "⚙ Settings");
            let st = if self.sel == settings_i && !self.focus_input { Style::new().add_modifier(Modifier::REVERSED) } else { grey };
            f.render_widget(Paragraph::new(Line::styled(trunc(&text, w), st)), row);
        }
    }

    fn draw_main(&mut self, f: &mut Frame, area: Rect, grey: Style, bold: Style) {
        let full = area;
        let area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        let w = area.width as usize;
        if let Some(path) = self.picked.lock().ok().and_then(|mut p| p.take()) { self.attach_file(&path); }
        if let Some(path) = self.picked_photo.lock().ok().and_then(|mut p| p.take()) { self.set_photo(&path); }
        let (in_rows, in_cursor) = self.input_rows(w.saturating_sub(4));
        let in_h = (in_rows.len() as u16).clamp(1, 5);
        let [title, rule1, body, rule2, input] = Layout::vertical([
            Constraint::Length(1), Constraint::Length(1), Constraint::Min(1), Constraint::Length(1), Constraint::Length(in_h),
        ]).areas(area);
        // rules run edge to edge so they meet the divider and the frame
        let rule1 = Rect { x: full.x, width: full.width, ..rule1 };
        let rule2_full = Rect { x: full.x, width: full.width, ..rule2 };
        self.rule_ys.1 = vec![rule1.y, rule2.y];
        let fw_ = full.width as usize;
        self.body = body;

        if self.protos.len() > 400 { self.protos.retain(|k, _| !k.0.contains('@')); }
        if self.scaled.len() > 100 { self.scaled.clear(); }
        if self.viewer.is_none() { self.players.retain(|k, _| !k.starts_with("view:")); }
        let Some(cur) = self.current.clone() else {
            self.players.clear();
            f.render_widget(Paragraph::new(Line::styled("pick a chat on the left", grey)), body);
            f.render_widget(rule_with(fw_, None, grey), rule1);
            f.render_widget(rule_with(fw_, None, grey), rule2_full);
            return;
        };
        // name · online / last seen (DMs), then the call button right after
        let status = if self.typing.get(&cur).is_some_and(|t| t.values().any(|at| at.elapsed() < Duration::from_secs(6))) { "typing…".to_string() }
            else { self.presence.get(&cur).cloned().unwrap_or_default() };
        let name = trunc(&self.title, w.saturating_sub(status.width() + 8));
        let mut head = vec![Span::styled(name.clone(), bold)];
        if !status.is_empty() { head.push(Span::styled(format!("  {status}"), grey)); }
        f.render_widget(Paragraph::new(Line::from(head)), title);

        self.call_hits.clear();
        let mut icons: Vec<(String, Style, u8)> = vec![];
        let mut small: Vec<(u8, Option<String>)> = vec![];
        // pictures in the title row stay hidden under centered popups that reach it
        let popup_open_top = self.popup.is_some() || self.profile.is_some() || self.settings.is_some() || self.viewer.is_some();
        match self.call.clone() {
            Some(c) if c.state != CallState::Ringing => {
                let status = match &c.state {
                    CallState::Calling => "calling…".to_string(),
                    CallState::Connecting => "connecting…".to_string(),
                    CallState::Active => c.since.map(|s| clock(s.elapsed().as_secs_f64())).unwrap_or_default(),
                    CallState::Ended(why) => why.clone(),
                    CallState::Ringing => String::new(),
                };
                let who = if c.chat == cur { String::new() } else { format!("{} · ", c.name) };
                let emo = if c.state == CallState::Active && !c.emojis.is_empty() { format!("{}  ", c.emojis) } else { String::new() };
                // click the status to bring the call window back
                icons.push((format!("{emo}{who}{status}"), grey, 5));
                if !matches!(c.state, CallState::Ended(_)) {
                    icons.push((if c.muted { "🔇".into() } else { "🎤".into() }, Style::new(), 2));
                    if c.state == CallState::Active { icons.push(("⧉".into(), if c.screen { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() }, 3)); }
                    icons.push(("✕".into(), bold, 4));
                }
                small = vec![
                    (2, if c.muted { self.icon("call_record_muted", None, WHITE, 40) } else { self.icon("group_calls_unmuted", None, WHITE, 40) }),
                    (3, self.icon("video_mini_screencast", None, if c.screen { WHITE } else { DIM }, 40)),
                    (4, self.icon("call_discard", None, RED, 40)),
                ];
            }
            None if self.dms.iter().any(|d| d.id == cur) => {
                icons.push(("📞".into(), Style::new(), 1));
                small = vec![(1, self.icon("call_answer", None, WHITE, 40))];
            }
            _ => {}
        }
        if !icons.is_empty() {
            let mut x = title.right();
            let mut pics: Vec<(String, Rect)> = vec![];
            for (text, st, act) in icons.into_iter().rev() {
                // a Telegram icon (2 cells) where we have one, else the text/emoji
                let pic = small.iter().find(|(a, _)| *a == act && act > 0).and_then(|(_, k)| k.clone());
                let tw_ = if pic.is_some() { 4 } else { text.width() as u16 + 2 };
                x = x.saturating_sub(tw_);
                let r = Rect { x, y: title.y, width: tw_, height: 1 };
                match pic {
                    Some(k) => pics.push((k, Rect { x: x + 1, y: title.y, width: 2, height: 1 })),
                    None => f.render_widget(Paragraph::new(Line::styled(format!(" {text} "), st)), r),
                }
                if act > 0 { self.call_hits.push((r, act)); }
            }
            if !popup_open_top { for (k, r) in pics { self.draw_pic(f, &k, r); } }
        }

        let mut lines: Vec<Line> = vec![];
        let mut slots: Vec<(usize, Img, u16, u16)> = vec![];
        let mut cards: Vec<(usize, String, u16, u16)> = vec![]; // (button line, code, x offset, width)
        let mut avs: Vec<(usize, Option<(String, Option<Peer>)>, String, String)> = vec![]; // (header line, picture, initials, name)
        let mut last: (&str, i64) = ("", 0);
        let fs = self.picker.font_size();
        let (fw, fh) = (fs.width.max(1) as f64, fs.height.max(1) as f64);
        // avatar: 2 rows tall, as many columns as makes it square
        let (av_c, av_r) = ((((2.0 * fh) / fw).round() as u16).clamp(2, 6), 2u16);
        let ind = av_c as usize + 1;
        let pad = " ".repeat(ind);
        let tw = w.saturating_sub(ind);
        let mut ranges: Vec<(usize, usize, String)> = vec![];
        let mut voice_rows: Vec<(usize, String)> = vec![];
        let read_to = self.read_out.get(&cur).copied().unwrap_or(0);
        let channel = self.guilds.iter().any(|g| g.id == "channels" && g.chans.iter().any(|c| c.id == cur));
        for m in self.msgs.get(&cur).map(|v| v.as_slice()).unwrap_or(&[]) {
            let first_line = lines.len();
            if m.author != last.0 || m.ts - last.1 > 420 || m.reply.is_some() {
                if !lines.is_empty() { lines.push(Line::raw("")); }
                if let Some(r) = &m.reply { lines.push(Line::styled(format!("{pad}{}", trunc(r, tw)), grey)); }
                avs.push((lines.len(), m.av.clone(), initials(&m.author), m.author.clone()));
                lines.push(Line::from(vec![Span::raw(pad.clone()), Span::styled(m.author.clone(), bold), Span::styled(format!("  {}", m.time), grey)]));
            }
            let mut last_text: Option<(usize, usize)> = None; // (line, width) of the last text line
            if !m.text.is_empty() || (m.images.is_empty() && m.voice.is_none()) {
                for l in wrap(&m.text, tw) { last_text = Some((lines.len(), l.width())); lines.push(Line::raw(format!("{pad}{l}"))); }
            }
            if let Some(v) = &m.voice {
                // Discord-style: ▶  ━━━━━━──────────  0:04 / 0:12
                let playing = self.voice.as_ref().filter(|p| p.src == v.src);
                let pos = playing.map_or(0.0, |p| p.started.elapsed().as_secs_f64().min(v.dur.max(0.0)));
                let bar_w = 24usize.min(tw.saturating_sub(20)).max(6);
                let filled = if v.dur > 0.0 { ((pos / v.dur) * bar_w as f64).round() as usize } else { 0 }.min(bar_w);
                let icon = if playing.is_some() { "⏸" } else if self.voice_want.as_deref() == Some(v.src.as_str()) { "…" } else { "▶" };
                if !v.name.is_empty() { lines.push(Line::styled(format!("{pad}♪ {}", trunc(&v.name, tw.saturating_sub(2))), grey)); }
                voice_rows.push((lines.len(), v.src.clone()));
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()), Span::styled(format!("{icon}  "), bold),
                    Span::styled("━".repeat(filled), Style::new()), Span::styled("─".repeat(bar_w - filled), grey),
                    Span::styled(format!("  {} / {}", clock(pos), clock(v.dur)), grey),
                ]));
                last_text = None;
            }
            for im in &m.images {
                let (pw, ph) = if im.w > 0 && im.h > 0 { (im.w as f64, im.h as f64) } else { (640.0, 360.0) };
                let (cn, rn) = (pw / fw, ph / fh);
                let sc = (IMG_MAX_COLS.min(tw) as f64 / cn).min(IMG_MAX_ROWS as f64 / rn).min(1.0);
                let (c, r) = (((cn * sc).round() as u16).max(1), ((rn * sc).round() as u16).max(1));
                slots.push((lines.len(), im.clone(), c, r));
                for _ in 0..r { lines.push(Line::raw("")); }
            }
            for code in &m.invites {
                let member = matches!(self.invites.get(code), Some(Inv::Ok { gid, .. }) if self.is_member(gid));
                let (card, brow, bx, bw) = invite_card(self.invites.get(code), member, tw, ind, grey, bold);
                cards.push((lines.len() + brow, code.clone(), bx, bw));
                if card.is_empty() { continue; }
                lines.extend(card);
            }
            if !m.images.is_empty() || !m.invites.is_empty() { last_text = None; }
            // tiny grey details, bottom right: reactions · edited · ✓ sent / ✓✓ read
            let mut meta: Vec<String> = m.reactions.iter().map(|(e, n, _)| if *n > 1 { format!("{e} {n}") } else { e.clone() }).collect();
            if m.edited { meta.push("edited".into()); }
            if m.out && !channel { meta.push(if m.id.parse::<i32>().unwrap_or(i32::MAX) <= read_to { "✓✓".into() } else { "✓".into() }); }
            if !meta.is_empty() {
                let meta = meta.join("  ");
                let mw = meta.width();
                match last_text {
                    Some((li, lw)) if ind + lw + 2 + mw <= w => {
                        let text: String = lines[li].spans.iter().map(|s| s.content.to_string()).collect();
                        let gap = w.saturating_sub(text.width() + mw);
                        lines[li] = Line::from(vec![Span::raw(text), Span::raw(" ".repeat(gap)), Span::styled(meta, grey)]);
                    }
                    _ => lines.push(Line::from(vec![Span::raw(" ".repeat(w.saturating_sub(mw))), Span::styled(meta, grey)])),
                }
            }
            last = (&m.author, m.ts);
            ranges.push((first_line, lines.len(), m.id.clone()));
        }
        let h = body.height as usize;
        let total = lines.len();
        // new messages arriving while scrolled up: keep the view where it is
        if self.grew { self.scroll += total.saturating_sub(self.last_total); self.grew = false; }
        self.last_total = total;
        self.scroll = self.scroll.min(total.saturating_sub(h));
        let start = total.saturating_sub(h + self.scroll);
        // reached the top: load older history
        let msgs = self.msgs.get(&cur);
        // buffer: start loading older history while still ~3 screens from the top
        if start < h * 3 && !self.no_more.contains(&cur) && !self.loading_older.contains(&cur) {
            if let (Some(first), Some(pref)) = (msgs.and_then(|v| v.first()), self.pref_of(&cur)) {
                let _ = self.cmd.send(Cmd::FetchBefore(cur.clone(), pref, first.id.parse().unwrap_or(0)));
                self.loading_older.insert(cur.clone());
            }
        }
        let top_note = if start == 0 && self.loading_older.contains(&cur) { Some(" loading older messages… ") }
            else if start == 0 && self.no_more.contains(&cur) && total > h { Some(" start of conversation ") }
            else { None };
        f.render_widget(rule_with(fw_, top_note, grey), rule1);
        let below = (self.scroll > 0).then(|| format!(" ↓ {} lines below · End jumps to latest ", self.scroll));
        // the reply bar sits on the line above the input
        f.render_widget(rule_with(fw_, below.as_deref(), grey), rule2_full);
        let bar = match (&self.editing, &self.reply_to) {
            (Some(_), _) => Some("✎ Editing message  (Esc cancels)".to_string()),
            (None, Some((_, what))) => Some(format!("↪ Replying to {what}  (Esc cancels)")),
            _ => None,
        };
        if let Some(b) = bar {
            f.render_widget(Paragraph::new(Line::styled(format!(" {} ", trunc(&b, w.saturating_sub(4))), grey)), Rect { x: area.x, width: (b.width() as u16 + 2).min(area.width), ..rule2 });
        }
        // "Sam is typing…": small and grey, bottom right of the chat
        let now = std::time::Instant::now();
        let typers: Vec<String> = self.typing.get(&cur).map(|t| t.iter()
            .filter(|(_, at)| now.duration_since(**at) < Duration::from_secs(6))
            .map(|(who, _)| self.people.get(&format!("av:{who}")).map(|p| p.1.clone()).filter(|n| !n.is_empty())
                .or_else(|| self.all_chats().find(|c| &c.id == who).map(|c| c.name.clone())).unwrap_or_else(|| "someone".into()))
            .collect()).unwrap_or_default();
        if !typers.is_empty() {
            let t = match typers.len() { 1 => format!(" {} is typing… ", typers[0]), 2 => format!(" {} and {} are typing… ", typers[0], typers[1]), n => format!(" {n} people are typing… ") };
            let tw_ = (t.width() as u16).min(area.width);
            f.render_widget(Paragraph::new(Line::styled(t, grey)), Rect { x: area.right().saturating_sub(tw_), width: tw_, ..rule2 });
        }
        self.voice_hits = voice_rows.into_iter().filter(|(l, _)| *l >= start && *l < start + h)
            .map(|(l, src)| (Rect { x: body.x, y: body.y + (l - start) as u16, width: body.width, height: 1 }, src)).collect();
        if self.voice.as_ref().is_some_and(|v| v.done()) { self.voice = None; }
        self.msg_hits = ranges.into_iter().filter(|(a, b, _)| *b > start && *a < start + h).map(|(a, b, id)| {
            let (vs, ve) = (a.max(start), b.min(start + h));
            (Rect { x: body.x, y: body.y + (vs - start) as u16, width: body.width, height: (ve - vs) as u16 }, id)
        }).collect();
        let mut shown: Vec<Line> = lines.into_iter().skip(start).take(h).collect();
        // images: draw the fully visible ones, a text stub for cut-off/loading/failed ones
        self.img_hits.clear();
        self.card_hits.clear();
        for (bl, code, bx, bw) in cards {
            if bl + h * 2 > start && bl < start + h * 3 { self.request_invite(&code); }
            if bl >= start && bl < start + h && bw > 0 {
                self.card_hits.push((Rect { x: body.x + bx, y: body.y + (bl - start) as u16, width: bw, height: 1 }, code));
            }
        }
        let popup_open = self.popup.is_some() || self.profile.is_some() || self.settings.is_some() || self.viewer.is_some();
        // ...only the pictures it actually covers (a picture would paint over it)
        let menu_r = self.menu.as_ref().map(|m| Self::menu_rect(m, f.area()));
        let panel_r = self.panel_open().then(|| self.panel_rect(f.area()));
        let covered = |r: Rect| menu_r.is_some_and(|mr| mr.intersects(r)) || panel_r.is_some_and(|pr| pr.intersects(r));
        let mut draws: Vec<(Rect, (String, u16, u16))> = vec![];
        let mut crops: Vec<(Rect, String, u16, u16, u16)> = vec![]; // (visible rect, image, cols, rows, rows cut off at the top)
        let mut vids: Vec<(Rect, String, u16, u16, u16)> = vec![]; // same, for playing videos
        let mut anim_draws: Vec<(Rect, (String, u16, u16))> = vec![];
        let mut on_screen: HashSet<String> = HashSet::new();
        let mut prebuilt = false;
        for (i, im, c, r) in slots {
            let (top, bot) = (i, i + r as usize);
            // buffer: fetch images up to 2 screens above / below the view
            let near = self.prefs.images && bot + h * 2 > start && top < start + h * 3;
            // videos: fetch the file when close, play while any part is visible
            let visible = bot > start && top < start + h;
            if let (Some(v), true, true) = (&im.video, self.prefs.autoplay && self.prefs.images, near) {
                self.want_video(&im.src.clone(), v.clone(), visible);
                if let (true, false, Some(Some(path)), false) = (visible, popup_open, self.videos.get(&im.src), im.name == "sticker") {
                    if !self.players.contains_key(&im.src) && self.players.len() < 6 {
                        let (bw, bh) = (c as f64 * fw, r as f64 * fh);
                        let (vw, vh) = if im.w > 0 && im.h > 0 { (im.w as f64, im.h as f64) } else { (bw, bh) };
                        let sc = (bw / vw).min(bh / vh);
                        let even = |x: f64| ((x as u32) / 2 * 2).max(2);
                        if let Some(p) = Player::start(path, even(vw * sc), even(vh * sc), Some((self.picker.clone(), c, r))) { self.players.insert(im.src.clone(), p); }
                    }
                    if self.players.contains_key(&im.src) { on_screen.insert(im.src.clone()); }
                }
            }
            // a video with no preview picture: don't download the whole file as a "picture"
            let still_ok = !(im.video.is_some() && matches!(im.dl, Dl::Doc(_)));
            if near && still_ok && !self.imgs.contains_key(&im.src) {
                self.imgs.insert(im.src.clone(), None);
                self.pending_img(&im);
            }
            // pre-encode one nearby off-screen image per frame so it's ready when it scrolls in
            let key = (im.src.clone(), c, r);
            if near && !prebuilt && !self.protos.contains_key(&key) {
                if let Some(Some(img)) = self.imgs.get(&im.src) {
                    let p = self.picker.new_protocol(img.clone(), Size::new(c, r), Resize::Fit(None)).ok();
                    self.protos.insert(key, p);
                    prebuilt = true;
                }
            }
            if bot <= start || top >= start + h { continue; }
            let fully = top >= start && bot <= start + h;
            let loaded = self.prefs.images && matches!(self.imgs.get(&im.src), Some(Some(_)));
            let stub_row = top.max(start) - start;
            let blocked = {
                let (vs, ve) = (top.max(start), bot.min(start + h));
                covered(Rect { x: body.x + ind as u16, y: body.y + (vs - start) as u16, width: c.min(body.width.saturating_sub(ind as u16)), height: (ve - vs) as u16 })
            };
            // stickers: pre-rendered loop (like Telegram) when fully on screen
            let sticker = im.name == "sticker" && im.video.is_some();
            if sticker && fully && !blocked && !popup_open && self.prefs.autoplay && self.prefs.images {
                if let Some(Some(path)) = self.videos.get(&im.src).cloned() {
                    let key = (im.src.clone(), c, r);
                    if !self.anims.contains_key(&key) {
                        let (bw, bh) = (c as f64 * fw, r as f64 * fh);
                        let (vw, vh) = if im.w > 0 && im.h > 0 { (im.w as f64, im.h as f64) } else { (bw, bh) };
                        let sc = (bw / vw).min(bh / vh);
                        let anim = Anim::start(path, self.picker.clone(), c, r, ((vw * sc) as u32).max(2), ((vh * sc) as u32).max(2));
                        self.anims.insert(key.clone(), anim);
                    }
                    let ready = self.anims.get(&key).is_some_and(|a| a.ready.load(std::sync::atomic::Ordering::Acquire) && a.frames.lock().is_ok_and(|f| !f.is_empty()));
                    if ready {
                        let rect = Rect { x: body.x + ind as u16, y: body.y + (top - start) as u16, width: c.min(body.width.saturating_sub(ind as u16)), height: r };
                        self.img_hits.push((rect, im.src.clone()));
                        anim_draws.push((rect, key));
                        continue;
                    }
                }
            }
            let has_frame = !sticker && !blocked && on_screen.contains(&im.src)
                && self.players.get(&im.src).is_some_and(|p| p.frame.lock().is_ok_and(|f| f.1.is_some()));
            if has_frame {
                let (vs, ve) = (top.max(start), bot.min(start + h));
                let rect = Rect { x: body.x + ind as u16, y: body.y + (vs - start) as u16, width: c.min(body.width.saturating_sub(ind as u16)), height: (ve - vs) as u16 };
                self.img_hits.push((rect, im.src.clone()));
                vids.push((rect, im.src.clone(), c, r, (vs - top) as u16));
            } else if loaded && !popup_open && !blocked {
                // only part on screen: draw that slice of the picture
                let (vs, ve) = (top.max(start), bot.min(start + h));
                let rect = Rect { x: body.x + ind as u16, y: body.y + (vs - start) as u16, width: c.min(body.width.saturating_sub(ind as u16)), height: (ve - vs) as u16 };
                self.img_hits.push((rect, im.src.clone()));
                if fully { draws.push((rect, (im.src.clone(), c, r))); }
                else { crops.push((rect, im.src.clone(), c, r, (vs - top) as u16)); }
            } else {
                let label = if !loaded && self.loading_imgs.contains(&im.src) { format!("{pad}[loading {}…]", im.name) }
                    else { format!("{pad}[image: {}]", im.name) };
                if let Some(l) = shown.get_mut(stub_row) { *l = Line::styled(trunc(&label, w), grey); }
                if loaded { self.img_hits.push((Rect { x: body.x, y: body.y + stub_row as u16, width: body.width, height: 1 }, im.src.clone())); }
            }
        }
        // avatars: picture when loaded, initials otherwise; only when both rows are on screen
        let mut av_marks: Vec<(Rect, String)> = vec![];
        self.person_hits.clear();
        for (top, av, ini, author) in avs {
            let near = top + h * 2 > start && top < start + h * 3;
            let av = av.map(|(k, p)| { let p = p.or_else(|| self.people.get(&k).and_then(|x| x.0.clone())); (k, p) });
            if let (Some((key, Some(peer))), true) = (&av, self.prefs.avatars) {
                if near && !self.imgs.contains_key(key) {
                    self.imgs.insert(key.clone(), None);
                    self.loading_imgs.insert(key.clone());
                    let _ = self.cmd.send(Cmd::Avatar(key.clone(), peer.clone()));
                }
            }
            let bot = top + av_r as usize;
            if bot <= start || top >= start + h { continue; }
            let (vs, ve) = (top.max(start), bot.min(start + h));
            let fully = vs == top && ve == bot;
            let rect = Rect { x: body.x, y: body.y + (vs - start) as u16, width: av_c.min(body.width), height: (ve - vs) as u16 };
            if let Some((key, Some(peer))) = &av {
                // click the picture or the name
                self.person_hits.push((rect, key.clone(), peer.clone(), author.clone()));
                let name_w = (author.width() as u16).min(body.width.saturating_sub(ind as u16));
                if top >= start { self.person_hits.push((Rect { x: body.x + ind as u16, y: body.y + (top - start) as u16, width: name_w, height: 1 }, key.clone(), peer.clone(), author.clone())); }
            }
            let real = av.as_ref().map(|(k, _)| k.clone()).filter(|k| self.prefs.avatars && matches!(self.imgs.get(k), Some(Some(_))));
            let pic = if popup_open || covered(rect) { None } else if real.is_some() { real } else {
                let seed = seed_of(av.as_ref().map_or("", |(k, _)| k.as_str()), &author);
                self.placeholder(seed, &author)
            };
            match pic {
                Some(key) if fully => draws.push((rect, (key, av_c, av_r))),
                Some(key) => crops.push((rect, key, av_c, av_r, (vs - top) as u16)),
                None if fully => av_marks.push((rect, ini)),
                None => {}
            }
        }
        f.render_widget(Paragraph::new(shown), body);
        let mark = Style::new().bg(Color::Indexed(238)).fg(Color::White).add_modifier(Modifier::BOLD);
        for (rect, ini) in av_marks {
            let w = rect.width as usize;
            let top = format!("{:^w$}", ini);
            f.render_widget(Paragraph::new(vec![Line::styled(top, mark), Line::styled(" ".repeat(w), mark)]), rect);
        }
        // stop videos that scrolled away (or when a popup covers the chat)
        let vkey = self.viewer.as_ref().map(|v| format!("view:{v}"));
        self.players.retain(|k, _| on_screen.contains(k) || vkey.as_deref() == Some(k.as_str()));
        // playing videos: new protocol only when there's a new frame (or the visible slice changed)
        {
            let fs = self.picker.font_size();
            let pfh = fs.height.max(1) as u32;
            for (rect, src, c, _r, skip) in vids {
                let Some(p) = self.players.get_mut(&src) else { continue };
                let (seq, frame) = match p.frame.lock() { Ok(f) => (f.0, f.1.clone()), Err(_) => continue };
                let want = (seq, skip, rect.height);
                let whole = skip == 0 && rect.height == _r;
                if p.seen != want && whole {
                    if let Ok(full) = p.full.lock() { if full.is_some() { p.proto = full.clone(); } }
                    p.seen = want;
                }
                if p.seen != want {
                    if let Some(fr) = frame {
                        let img = if skip == 0 && rect.height as u32 * pfh >= fr.height() { fr } else {
                            let y0 = (skip as u32 * pfh).min(fr.height());
                            let hh = (rect.height as u32 * pfh).min(fr.height() - y0).max(1);
                            fr.crop_imm(0, y0, fr.width(), hh)
                        };
                        p.proto = self.picker.new_protocol(img, Size::new(c, rect.height), Resize::Fit(None)).ok();
                    }
                    p.seen = want;
                }
                if let Some(pr) = &p.proto { f.render_widget(Image::new(pr), rect); }
            }
        }
        // stickers: show the frame for the current time from the pre-rendered loop
        for (rect, key) in anim_draws {
            let Some(a) = self.anims.get(&key) else { continue };
            let fps = a.fps.lock().map(|f| *f).unwrap_or(30.0);
            if let Ok(frames) = a.frames.lock() {
                if !frames.is_empty() {
                    let i = (a.t0.elapsed().as_secs_f64() * fps) as usize % frames.len();
                    f.render_widget(Image::new(&frames[i]), rect);
                }
            }
        }
        if self.anims.len() > 60 { self.anims.clear(); }
        // cut-off pictures: scale once to the full cell box, then crop the visible rows
        let fs = self.picker.font_size();
        let (pfw, pfh) = (fs.width.max(1) as u32, fs.height.max(1) as u32);
        for (rect, src, c, r, skip) in crops {
            let vis = rect.height;
            let pk = (format!("{src}@{skip}+{vis}"), c, vis);
            if !self.protos.contains_key(&pk) {
                let sk = (src.clone(), c, r);
                if !self.scaled.contains_key(&sk) {
                    if let Some(Some(img)) = self.imgs.get(&src) {
                        let sc = img.resize(c as u32 * pfw, r as u32 * pfh, image::imageops::FilterType::Triangle);
                        self.scaled.insert(sk.clone(), sc);
                    }
                }
                let proto = self.scaled.get(&sk).and_then(|sc| {
                    let y0 = (skip as u32 * pfh).min(sc.height());
                    let hh = (vis as u32 * pfh).min(sc.height() - y0);
                    if hh == 0 { return None; }
                    self.picker.new_protocol(sc.crop_imm(0, y0, sc.width(), hh), Size::new(c, vis), Resize::Fit(None)).ok()
                });
                self.protos.insert(pk.clone(), proto);
            }
            if let Some(Some(p)) = self.protos.get(&pk) { f.render_widget(Image::new(p), rect); }
        }
        for (rect, key) in draws {
            if !self.protos.contains_key(&key) {
                let p = self.imgs.get(&key.0).and_then(|o| o.clone())
                    .and_then(|img| self.picker.new_protocol(img, Size::new(key.1, key.2), Resize::Fit(None)).ok());
                self.protos.insert(key.clone(), p);
            }
            if let Some(Some(p)) = self.protos.get(&key) { f.render_widget(Image::new(p), rect); }
        }

        let prompt = self.prompt();
        let st = if self.focus_input { Style::new() } else { grey };
        let pst = if self.attach.is_some() { bold } else { st };
        // show the rows around the cursor (max 5)
        let first = in_cursor.0.saturating_sub(in_h as usize - 1);
        let mut out = vec![];
        for (i, row) in in_rows.iter().enumerate().skip(first).take(in_h as usize) {
            let lead = if i == 0 { Span::styled(prompt.clone(), pst) } else { Span::raw(" ".repeat(prompt.width())) };
            out.push(Line::from(vec![lead, Span::styled(row.clone(), st)]));
        }
        f.render_widget(Paragraph::new(out), Rect { width: input.width.saturating_sub(4), ..input });
        // + : send a file (bottom right, next to the typing box)
        let plus = Rect { x: input.right().saturating_sub(3), y: input.bottom().saturating_sub(1), width: 3, height: 1 };
        // grey like the rest; lights up under the mouse
        let pst_ = if self.plus_hover { Style::new().add_modifier(Modifier::REVERSED) } else { grey };
        f.render_widget(Paragraph::new(Line::styled(" + ", pst_)), plus);
        self.plus_rect = plus;
        if self.focus_input {
            f.set_cursor_position((input.x + (prompt.width() + in_cursor.1) as u16, input.y + (in_cursor.0 - first) as u16));
        }
    }

    fn prompt(&self) -> String {
        match &self.attach {
            Some(a) => format!("› [{} {} KB] ", a.name, a.data.len().div_ceil(1024)),
            None => "› ".to_string(),
        }
    }

    /// the input split into screen rows (by newlines and by width) + the cursor's (row, column)
    fn input_rows(&self, w: usize) -> (Vec<String>, (usize, usize)) {
        let room = w.saturating_sub(self.prompt().width() + 1).max(1);
        let mut rows = vec![String::new()];
        let mut col = 0usize;
        let mut cur = (0, 0);
        for (i, ch) in self.input.chars().enumerate() {
            if i == self.cursor { cur = (rows.len() - 1, col); }
            if ch == '\n' { rows.push(String::new()); col = 0; continue; }
            let cw = ch.width().unwrap_or(0);
            if col + cw > room { rows.push(String::new()); col = 0; }
            rows.last_mut().unwrap().push(ch);
            col += cw;
        }
        if self.cursor >= self.input.chars().count() {
            if col >= room { rows.push(String::new()); col = 0; }
            cur = (rows.len() - 1, col);
        }
        (rows, cur)
    }
}

// ───────────────────────────── main ─────────────────────────────

fn backend_cache_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/telegram-tui")
}

fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/telegram-tui")
}

fn prompt(msg: &str) -> io::Result<String> {
    print!("{msg}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line)? == 0 { return Err(io::Error::other("cancelled")); }
    Ok(line.trim().to_string())
}

fn prompt_hidden(msg: &str) -> io::Result<String> {
    let _ = std::process::Command::new("stty").arg("-echo").stdin(std::process::Stdio::inherit()).status();
    let r = prompt(msg);
    let _ = std::process::Command::new("stty").arg("echo").stdin(std::process::Stdio::inherit()).status();
    println!();
    r
}

fn write_private(path: &PathBuf, data: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(data.as_bytes())
}

// api_id + api_hash from my.telegram.org, asked once
fn load_api() -> io::Result<(i32, String)> {
    let path = config_dir().join("api");
    if let Ok(t) = fs::read_to_string(&path) {
        let mut it = t.split_whitespace();
        if let (Some(Ok(id)), Some(hash)) = (it.next().map(str::parse), it.next()) { return Ok((id, hash.to_string())); }
    }
    println!("telegram-tui needs a Telegram API key (free, one minute, only once):");
    println!("  1. open https://my.telegram.org and log in with your phone number");
    println!("  2. click \"API development tools\", fill in any app title/short name, create");
    println!("  3. copy the api_id (a number) and api_hash (32 characters) here\n");
    let id: i32 = loop {
        match prompt("api_id: ")?.parse() { Ok(v) => break v, Err(_) => println!("that should be a number") }
    };
    let hash = loop {
        let h = prompt("api_hash: ")?;
        if h.len() == 32 && h.chars().all(|c| c.is_ascii_hexdigit()) { break h; }
        println!("that should be 32 letters/digits (0-9, a-f)");
    };
    write_private(&path, &format!("{id} {hash}\n"))?;
    Ok((id, hash))
}

// where Telegram says it sent the login code
fn where_code(t: &grammers_client::client::LoginToken) -> String {
    use grammers_client::tl::enums::auth::SentCodeType as T;
    match &t.sent {
        T::App(_) => "Telegram sent the code to your Telegram app, not by SMS: open Telegram on your phone or desktop and look for a message from \"Telegram\" (the chat with the blue tick).".into(),
        T::Sms(_) | T::SmsWord(_) | T::SmsPhrase(_) | T::FirebaseSms(_) => "Telegram sent the code by SMS.".into(),
        T::Call(_) => "Telegram is calling you with the code.".into(),
        T::FlashCall(_) | T::MissedCall(_) => "Telegram is giving you a missed call: the code is the last digits of the calling number.".into(),
        T::EmailCode(e) => format!("Telegram sent the code by email to {}.", e.email_pattern),
        T::FragmentSms(f) => format!("Telegram sent the code to your Fragment number: check {}", f.url),
        T::SetUpEmailRequired(_) => "Telegram wants a login email first: in the Telegram phone app go to Settings → Privacy and Security → Login Email, set one, then run telegram-tui again.".into(),
    }
}

fn resend_hint(t: &grammers_client::client::LoginToken) -> String {
    use grammers_client::tl::enums::auth::CodeType as C;
    match &t.next {
        Some(C::Sms) | Some(C::FragmentSms) => " (or just Enter to get it by SMS instead)".into(),
        Some(C::Call) => " (or just Enter to get a phone call instead)".into(),
        Some(_) => " (or just Enter to send it again)".into(),
        None => String::new(),
    }
}

fn qr_text(url: &str) -> String {
    use qrcode::render::unicode::Dense1x2;
    match qrcode::QrCode::new(url.as_bytes()) {
        // dark terminal: light modules are drawn, dark ones left black
        Ok(code) => code.render::<Dense1x2>().dark_color(Dense1x2::Light).light_color(Dense1x2::Dark).quiet_zone(true).build(),
        Err(_) => url.to_string(),
    }
}

async fn finish_password(client: &Client, mut pt: grammers_client::client::PasswordToken) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let hint = pt.hint().map(|h| format!(" (hint: {h})")).unwrap_or_default();
        match client.check_password(pt, prompt_hidden(&format!("2FA password{hint}: "))?).await {
            Ok(_) => return Ok(()),
            Err(SignInError::InvalidPassword(t)) => { println!("wrong password"); pt = t; }
            Err(e) => return Err(e.into()),
        }
    }
}

async fn qr_login(client: &Client, api_hash: &str) -> Result<(), Box<dyn std::error::Error>> {
    use grammers_client::client::QrLogin;
    let mut shown = String::new();
    let started = std::time::Instant::now();
    loop {
        match client.qr_login_poll(api_hash).await? {
            QrLogin::Pending(url) => {
                if url != shown {
                    print!("\x1b[2J\x1b[H");
                    println!("Scan this with Telegram on your phone:");
                    println!("  Settings → Devices → Link Desktop Device\n");
                    println!("{}", qr_text(&url));
                    println!("(the code refreshes by itself; Ctrl+C to cancel)");
                    shown = url;
                }
            }
            QrLogin::Done(_) => { println!("logged in, starting…"); return Ok(()); }
            QrLogin::PasswordRequired(pt) => {
                println!("scanned! your account has a 2FA password:");
                finish_password(client, pt).await?;
                println!("logged in, starting…");
                return Ok(());
            }
        }
        if started.elapsed() > Duration::from_secs(600) { return Err("QR login timed out, run telegram-tui again".into()); }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn login(client: &Client, api_hash: &str) -> Result<(), Box<dyn std::error::Error>> {
    if client.is_authorized().await? { return Ok(()); }
    println!("\nLog in to Telegram.");
    let first = prompt("Press Enter to log in with a QR code (scan it with Telegram on your phone),\nor type your phone number with country code to get a code instead: ")?;
    if first.is_empty() { return qr_login(client, api_hash).await; }
    let mut first = Some(first);
    let token = loop {
        let phone = match first.take() { Some(p) => p, None => prompt("phone number (with country code, e.g. +31612345678): ")? };
        match client.request_login_code(&phone, api_hash).await {
            Ok(t) => break t,
            Err(e) => println!("couldn't send a code: {e}"),
        }
    };
    let mut token = token;
    println!("{}", where_code(&token));
    if matches!(token.sent, grammers_client::tl::enums::auth::SentCodeType::SetUpEmailRequired(_)) {
        return Err("set up a login email in the phone app first".into());
    }
    let code = loop {
        let c = prompt(&format!("code{}: ", resend_hint(&token)))?;
        if !c.is_empty() { break c; }
        if token.next.is_none() { println!("Telegram doesn't offer another way to send it; wait a minute and check again"); continue; }
        match client.resend_login_code(&mut token).await {
            Ok(()) => println!("{}", where_code(&token)),
            Err(e) => println!("couldn't resend: {e}"),
        }
    };
    let mut res = client.sign_in(&token, &code).await;
    loop {
        match res {
            Ok(_) => break,
            Err(SignInError::InvalidCode) => { println!("wrong code, try again"); res = client.sign_in(&token, &prompt("code: ")?).await; }
            Err(SignInError::PasswordRequired(pt)) | Err(SignInError::InvalidPassword(pt)) => {
                let hint = pt.hint().map(|h| format!(" (hint: {h})")).unwrap_or_default();
                res = client.check_password(pt, prompt_hidden(&format!("2FA password{hint}: "))?).await;
                if res.is_err() { println!("that didn't work"); }
            }
            Err(SignInError::SignUpRequired) => return Err("this number has no Telegram account yet: sign up in the phone app first".into()),
            Err(e) => return Err(e.into()),
        }
    }
    println!("logged in, starting…");
    Ok(())
}

// walk up the process tree looking for a terminal that answers graphics queries
// (foot is configured with TERM=xterm-256color, so TERM alone can't tell)
fn parent_terminal_answers() -> bool {
    let mut pid = std::process::id();
    for _ in 0..12 {
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
        let (Some(a), Some(b)) = (stat.find('('), stat.rfind(')')) else { return false };
        let comm = &stat[a + 1..b];
        if ["foot", "kitty", "wezterm-gui", "ghostty"].contains(&comm) { return true; }
        match stat[b + 2..].split(' ').nth(1).and_then(|x| x.parse::<u32>().ok()) {
            Some(pp) if pp > 1 => pid = pp,
            _ => return false,
        }
    }
    false
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().any(|a| a == "--probe") {
        let _ = ratatui::crossterm::terminal::enable_raw_mode();
        let r = Picker::from_query_stdio();
        let _ = ratatui::crossterm::terminal::disable_raw_mode();
        let out = match r {
            Ok(p) => format!("graphics: {:?}, font {}x{}, detected terminal: {}", p.protocol_type(), p.font_size().width, p.font_size().height, parent_terminal_answers()),
            Err(e) => format!("query failed: {e:?}"),
        };
        println!("{out}");
        return Ok(());
    }
    let dir = config_dir();
    fs::create_dir_all(&dir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let session_path = dir.join("session.sqlite");
    let rt = tokio::runtime::Runtime::new()?;
    let session = Arc::new(rt.block_on(SqliteSession::open(&session_path))?);
    {
        // the session file is a login: keep it private from the start
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&session_path, fs::Permissions::from_mode(0o600))?;
    }
    let (api_id, api_hash) = load_api()?;
    let SenderPool { runner, updates, handle } = SenderPool::new(Arc::clone(&session), api_id);
    let client = Client::new(handle);
    rt.spawn(runner.run());

    if std::env::args().any(|a| a == "--logout") {
        let _ = rt.block_on(client.sign_out());
        drop(session);
        let _ = fs::remove_file(&session_path);
        println!("logged out");
        return Ok(());
    }
    rt.block_on(login(&client, &api_hash))?;

    let (etx, mut erx) = unbounded_channel();
    let (ctx, crx) = unbounded_channel();
    let stream = rt.block_on(client.stream_updates(updates, UpdatesConfiguration { catch_up: false }))
        .map_err(|e| io::Error::other(e.to_string()))?;
    let (call_tx, call_rx) = unbounded_channel();
    rt.spawn(backend::updates(stream, etx.clone(), call_tx.clone()));
    {
        // the call engine isn't thread-safe enough for the main runtime: it gets its own thread + runtime
        let (c, tx) = (client.clone(), etx.clone());
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() { rt.block_on(calls::run(c, call_rx, tx)); }
        });
    }
    rt.spawn(backend::run(client.clone(), crx, etx));

    let mut term = ratatui::init();
    // only query terminals known to answer: an unanswered query leaves a reader eating keypresses
    let term_name = std::env::var("TERM").unwrap_or_default();
    let answers = ["foot", "kitty", "wezterm", "ghostty"].iter().any(|t| term_name.contains(t))
        || std::env::var("KITTY_WINDOW_ID").is_ok() || std::env::var("WEZTERM_EXECUTABLE").is_ok()
        || parent_terminal_answers();
    let mut picker = if answers && std::env::var("TELEGRAM_TUI_IMAGES").as_deref() != Ok("blocks") {
        Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks())
    } else {
        Picker::halfblocks()
    };
    picker.set_background_color(Some(image::Rgba([0, 0, 0, 255])));
    let _ = execute!(io::stdout(), EnableMouseCapture, EnableBracketedPaste, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    let mut app = App::new(ctx, picker);
    app.calls = Some(call_tx);
    let res = (|| -> io::Result<()> {
        loop {
            while let Ok(ev) = erx.try_recv() { app.on_event(ev); }
            // synchronized update: foot only shows the finished frame (no flicker, and no cursor
            // caught mid-frame on an animating sticker)
            let _ = execute!(io::stdout(), ratatui::crossterm::terminal::BeginSynchronizedUpdate);
            let drawn = term.draw(|f| app.draw(f));
            let _ = execute!(io::stdout(), ratatui::crossterm::terminal::EndSynchronizedUpdate);
            drawn?;
            if app.quit { return Ok(()); }

            if event::poll(Duration::from_millis(33))? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
                    Event::Mouse(m) => app.on_mouse(m),
                    Event::Paste(t) => app.on_paste(t),
                    _ => {}
                }
            }
        }
    })();
    let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags, DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    if app.logged_out {
        let _ = fs::remove_file(&session_path);
        println!("logged out of telegram-tui");
    }
    rt.shutdown_background();
    Ok(res?)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(c: KeyCode) -> KeyEvent { KeyEvent::new(c, KeyModifiers::NONE) }
    fn ctrl(c: char) -> KeyEvent { KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL) }
    fn typed(app: &mut App, t: &str) { for c in t.chars() { app.on_key(key(KeyCode::Char(c))); } }

    #[test]
    fn editing_and_join() {
        let (tx, _rx) = unbounded_channel();
        let mut app = App::new(tx, Picker::halfblocks());
        app.focus_input = true;
        typed(&mut app, "hello world");
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        typed(&mut app, "X");
        assert_eq!(app.input, "hello worXld");
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(app.cursor, 6);
        app.on_key(key(KeyCode::Delete));
        assert_eq!(app.input, "hello orXld");
        app.on_key(ctrl('w'));
        assert_eq!(app.input, "orXld");
        app.on_key(key(KeyCode::Left)); // at start → back to sidebar
        assert!(!app.focus_input);
        // + opens the join popup; typing goes into the popup, not the draft
        app.on_key(key(KeyCode::Char('+')));
        assert!(app.popup.as_ref().is_some_and(|p| p.entering));
        typed(&mut app, "https://t.me/+AbC-12x?x=1");
        assert_eq!(app.input, "orXld");
        app.on_key(key(KeyCode::Enter));
        assert!(app.popup.as_ref().is_some_and(|p| !p.entering && p.code == "+AbC-12x"));
        assert!(matches!(app.invites.get("+AbC-12x"), Some(Inv::Loading)));
        app.on_key(key(KeyCode::Esc));
        assert!(app.popup.is_none());
        assert_eq!(find_invites("join t.me/+abcDEF and https://t.me/joinchat/XyZ or t.me/rustlang/123, t.me/+abcDEF, t.me/s/x, about.me/foo"), vec!["+abcDEF", "+XyZ", "@rustlang"]);
        // esc in the sidebar no longer quits
        app.on_key(key(KeyCode::Esc));
        assert!(!app.quit);
        assert_eq!(invite_code("https://t.me/rustlang/"), "@rustlang");
        assert_eq!(invite_code("@rustlang"), "@rustlang");
        assert_eq!(invite_code("t.me/joinchat/Abc"), "+Abc");
    }

    #[test]
    fn render_settings() {
        let (tx, _rx) = unbounded_channel();
        let mut app = App::new(tx, Picker::halfblocks());
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        app.open_settings();
        term.draw(|f| app.draw(f)).unwrap();
        let b = term.backend().buffer().clone();
        println!("{}", (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>().join("\n"));
        // Notifications page toggles and Esc goes back
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Enter));
        assert!(app.settings.as_ref().is_some_and(|s| s.page == Page::Notify));
        app.on_key(key(KeyCode::Esc));
        assert!(app.settings.as_ref().is_some_and(|s| s.page == Page::Main && s.sel == 1));
        app.on_key(key(KeyCode::Esc));
        assert!(app.settings.is_none());
    }

    #[test]
    fn render_card_and_popup() {
        let (tx, _rx) = unbounded_channel();
        let mut app = App::new(tx, Picker::halfblocks());
        app.current = Some("1".into());
        app.title = "#general  ·  Test".into();
        let msg = Msg { id: "9".into(), ts: 0, time: "14:00".into(), author: "sam".into(), reply: None, reply_id: None,
            text: "come hang out https://t.me/+abc".into(), images: vec![], invites: vec!["+abc".into()], av: None,
            out: false, edited: true, reactions: vec![("👍".into(), 2, false)], raw_text: "come hang out https://t.me/+abc".into(), voice: None };
        app.msgs.insert("1".into(), vec![msg]);
        app.no_more.insert("1".into());
        app.invites.insert("+abc".into(), Inv::Ok { name: "Rust Lovers".into(), members: Some(1234), online: None, gid: String::new(), kind: "GROUP".into() });
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 28)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let dump = |t: &ratatui::Terminal<ratatui::backend::TestBackend>| {
            let b = t.backend().buffer();
            (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>().join("\n")
        };
        println!("{}", dump(&term));
        assert_eq!(app.card_hits.len(), 1);
        // right-click the message → menu → Reply
        let row = app.msg_hits[0].0;
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right), column: row.x + 5, row: row.y, modifiers: KeyModifiers::NONE });
        assert!(app.menu.is_some());
        term.draw(|f| app.draw(f)).unwrap();
        println!("{}", dump(&term));
        app.on_key(key(KeyCode::Enter));
        assert!(app.menu.is_none() && app.reply_to.as_ref().is_some_and(|r| r.0 == 9));
        term.draw(|f| app.draw(f)).unwrap();
        println!("{}", dump(&term));
        // Esc cancels the reply; Delete needs a second click
        app.on_key(key(KeyCode::Esc));
        assert!(app.reply_to.is_none());
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right), column: row.x + 5, row: row.y, modifiers: KeyModifiers::NONE });
        app.on_key(key(KeyCode::Down)); app.on_key(key(KeyCode::Down)); app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Enter));
        assert!(app.menu.as_ref().is_some_and(|m| m.confirm));
        // hover: draw once so the menu knows its rect, then move the mouse onto "Copy Text"
        term.draw(|f| app.draw(f)).unwrap();
        let mr = app.menu.as_ref().unwrap().rect;
        app.on_mouse(MouseEvent { kind: MouseEventKind::Moved, column: mr.x + 2, row: mr.y + 2, modifiers: KeyModifiers::NONE });
        assert!(app.menu.as_ref().is_some_and(|m| m.sel == 1 && !m.confirm));
        app.on_key(key(KeyCode::Up)); // keys still work after hovering
        assert_eq!(app.menu.as_ref().unwrap().sel, 0);
        app.on_mouse(MouseEvent { kind: MouseEventKind::Moved, column: mr.x + 2, row: mr.y + 3, modifiers: KeyModifiers::NONE });
        assert_eq!(app.menu.as_ref().unwrap().sel, 2); // and the mouse again
        app.on_key(key(KeyCode::Esc));
        let hit = app.card_hits[0].0;
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: hit.x + 1, row: hit.y, modifiers: KeyModifiers::NONE });
        assert!(app.popup.is_some());
        term.draw(|f| app.draw(f)).unwrap();
        println!("{}", dump(&term));
    }
}

#[cfg(test)]
mod qr_tests {
    #[test]
    fn qr_renders() {
        let q = super::qr_text("tg://login?token=AQIDBAUGBwgJCgsMDQ4PEA");
        println!("{q}");
        assert!(q.lines().count() > 10 && q.contains('█'));
    }
}

#[cfg(test)]
mod video_tests {
    #[test]
    fn player_makes_frames() {
        let clip = std::env::temp_dir().join("telegram-tui-test.mp4");
        let ffmpeg = format!("{}/.local/bin/ffmpeg", std::env::var("HOME").unwrap());
        let ok = std::process::Command::new(&ffmpeg).args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25", "-t", "2", "-pix_fmt", "yuv420p"]).arg(&clip).status();
        if !ok.is_ok_and(|s| s.success()) { eprintln!("no ffmpeg, skipping"); return; }
        let p = super::Player::start(&clip, 160, 120, None).expect("ffmpeg starts");
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let (n, f) = p.frame.lock().map(|f| (f.0, f.1.clone())).unwrap();
        println!("frames so far: {n}");
        assert!(n >= 5, "got {n} frames");
        let f = f.unwrap();
        assert_eq!((f.width(), f.height()), (160, 120));
        drop(p); // kills ffmpeg
    }
}

#[cfg(test)]
mod viewer_tests {
    use super::*;
    #[test]
    fn viewer_opens_and_closes() {
        let (tx, _rx) = unbounded_channel();
        let mut app = App::new(tx, Picker::halfblocks());
        app.current = Some("1".into());
        app.msgs.insert("1".into(), vec![]);
        app.imgs.insert("1:5".into(), Some(DynamicImage::ImageRgb8(image::RgbImage::from_pixel(400, 300, image::Rgb([200, 50, 50])))));
        app.open_image("1:5");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let b = term.backend().buffer().clone();
        let text: String = (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>().join("\n");
        println!("{text}");
        assert!(text.contains("esc close"));
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)); // only one picture: stays
        assert_eq!(app.viewer.as_deref(), Some("1:5"));
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 50, row: 15, modifiers: KeyModifiers::NONE });
        assert!(app.viewer.is_none());
    }
}

#[cfg(test)]
mod anim_tests {
    use super::*;
    #[test]
    fn sticker_anim_prerenders() {
        // a 30-frame tgs: the red square sliding across
        let json = r#"{"v":"5.5.2","fr":30,"ip":0,"op":30,"w":512,"h":512,"nm":"t","ddd":0,"assets":[],"layers":[{"ddd":0,"ind":1,"ty":4,"nm":"s","sr":1,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":1,"k":[{"t":0,"s":[100,256,0],"i":{"x":[0.5],"y":[0.5]},"o":{"x":[0.5],"y":[0.5]}},{"t":29,"s":[412,256,0]}]},"a":{"a":0,"k":[0,0,0]},"s":{"a":0,"k":[100,100,100]}},"ao":0,"shapes":[{"ty":"rc","d":1,"s":{"a":0,"k":[100,100]},"p":{"a":0,"k":[0,0]},"r":{"a":0,"k":0},"nm":"r"},{"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100},"nm":"f"}],"ip":0,"op":30,"st":0,"bm":0}]}"#;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, json.as_bytes()).unwrap();
        let path = std::env::temp_dir().join("telegram-tui-test.tgs");
        std::fs::write(&path, gz.finish().unwrap()).unwrap();
        let t = std::time::Instant::now();
        let a = Anim::start(path, Picker::halfblocks(), 16, 8, 160, 160);
        while !a.ready.load(std::sync::atomic::Ordering::Acquire) && t.elapsed().as_secs() < 10 { std::thread::sleep(std::time::Duration::from_millis(10)); }
        let n = a.frames.lock().unwrap().len();
        println!("{n} frames pre-rendered in {:?}", t.elapsed());
        assert_eq!(n, 30);
    }
}

#[cfg(test)]
mod voice_tests {
    #[test]
    fn voice_plays_silence() {
        let clip = std::env::temp_dir().join("telegram-tui-silence.ogg");
        let ff = super::ffmpeg_bin().expect("ffmpeg");
        let ok = std::process::Command::new(&ff).args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono", "-t", "0.6", "-c:a", "libopus"]).arg(&clip).status();
        if !ok.is_ok_and(|s| s.success()) { eprintln!("no opus encoder, skipping"); return; }
        let v = super::VoicePlay::start("x", &clip, 0.6).expect("player starts");
        assert!(!v.done());
        std::thread::sleep(std::time::Duration::from_millis(1300));
        assert!(v.done());
        assert_eq!(super::clock(72.4), "1:12");
        drop(v); // kills ffmpeg + aplay
    }
}

#[cfg(test)]
mod call_tests {
    use super::*;
    fn dump(t: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
        let b = t.backend().buffer();
        (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }
    #[test]
    fn call_popup_and_controls() {
        let (tx, _rx) = unbounded_channel();
        let mut app = App::new(tx, Picker::halfblocks());
        let (ctx, mut crx) = unbounded_channel();
        app.calls = Some(ctx);
        app.current = Some("7".into());
        app.title = "Sam".into();
        app.msgs.insert("7".into(), vec![]);
        app.on_event(Ev::Call(Some(CallUi { chat: "7".into(), name: "Sam".into(), state: CallState::Ringing, incoming: true, since: None, muted: false, screen: false, emojis: String::new() })));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 24)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let t = dump(&term);
        println!("{t}");
        assert!(t.contains("Incoming call") && t.contains("Accept") && t.contains("Decline"));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // Accept is preselected
        assert!(matches!(crx.try_recv(), Ok(CallIn::Accept)));
        app.on_event(Ev::Call(Some(CallUi { chat: "7".into(), name: "Sam".into(), state: CallState::Active, incoming: true, since: Some(std::time::Instant::now()), muted: true, screen: false, emojis: "🐱🍕🚀🎈".into() })));
        term.draw(|f| app.draw(f)).unwrap();
        let t = dump(&term);
        println!("{t}");
        // the call window is up with its buttons; Esc tucks it into the top-right controls
        assert!(t.contains("End") && t.contains("Screen") && (t.contains("Mute") || t.contains("Unmute")));
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.panel_open(), "esc doesn't hide it anymore");
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 1, row: 1, modifiers: KeyModifiers::NONE });
        assert!(app.panel_open(), "neither does clicking outside");
        app.on_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(!app.panel_open());
        term.draw(|f| app.draw(f)).unwrap();
        let t = dump(&term);
        // top right: timer + the hang-up control (a Telegram icon when the icon files are there, else ✕)
        assert!(t.lines().nth(1).unwrap().contains("0:00") && app.call_hits.iter().any(|h| h.1 == 4));
        // Ctrl+G brings it back, again hides it
        app.on_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.panel_open());
        app.on_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(!app.panel_open());
        let hang = app.call_hits.iter().find(|h| h.1 == 4).unwrap().0;
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: hang.x + 1, row: hang.y, modifiers: KeyModifiers::NONE });
        assert!(matches!(crx.try_recv(), Ok(CallIn::Hangup)));
    }
}

#[cfg(test)]
mod icon_tests {
    use super::*;
    #[test]
    fn telegram_icons_render() {
        let specs: [(&str, Option<[u8; 3]>, [u8; 3]); 6] = [
            ("group_calls_unmuted", Some(GREY_BTN), WHITE), ("call_record_muted", Some(WHITE), DARK),
            ("video_mini_screencast", Some(GREY_BTN), WHITE), ("call_discard", Some(RED), WHITE),
            ("call_answer", Some(GREEN), WHITE), ("group_calls_unmuted", None, WHITE),
        ];
        let imgs: Vec<_> = specs.iter().filter_map(|(n, c, t)| icon_image(n, *c, *t, 120)).collect();
        if imgs.is_empty() { eprintln!("icons not downloaded, skipping"); return; }
        assert_eq!(imgs.len(), specs.len());
        // a strip to look at
        let mut strip = image::RgbImage::new(130 * imgs.len() as u32, 130);
        for (i, im) in imgs.iter().enumerate() { image::imageops::overlay(&mut strip, &im.to_rgb8(), 130 * i as i64 + 5, 5); }
        let out = std::env::temp_dir().join("telegram-tui-icons.png");
        strip.save(&out).unwrap();
        println!("strip: {}", out.display());
    }
}

#[cfg(test)]
mod presence_tests {
    use super::*;
    #[test]
    fn title_shows_last_seen() {
        let (tx, _rx) = unbounded_channel();
        let mut app = App::new(tx, Picker::halfblocks());
        app.current = Some("7".into());
        app.title = "Sam".into();
        app.msgs.insert("7".into(), vec![]);
        app.on_event(Ev::Presence("7".into(), "last seen at 14:52".into()));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 8)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let b = term.backend().buffer().clone();
        let row: String = (0..b.area.width).map(|x| b[(x, 1)].symbol().to_string()).collect();
        println!("{row}");
        assert!(row.contains("Sam  last seen at 14:52"));
        app.on_event(Ev::Presence("7".into(), "online".into()));
        term.draw(|f| app.draw(f)).unwrap();
        let b = term.backend().buffer().clone();
        let row: String = (0..b.area.width).map(|x| b[(x, 1)].symbol().to_string()).collect();
        assert!(row.contains("Sam  online"));
    }

    #[test]
    fn right_click_chat_list_deletes() {
        use grammers_client::session::types::{PeerAuth, PeerId, PeerRef};
        let (tx, mut rx) = unbounded_channel();
        let mut app = App::new(tx, Picker::halfblocks());
        let pref = PeerRef { id: PeerId::user(5).unwrap(), auth: PeerAuth::default() };
        app.dms.push(Chan { id: "5".into(), name: "sam".into(), pref });
        app.dms_open = true;
        app.current = Some("5".into());
        app.msgs.insert("5".into(), vec![]);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 20)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let side = app.side;
        // row 1 of the list = the DM
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right), column: side.x + 3, row: side.y + 1, modifiers: KeyModifiers::NONE });
        let m = app.menu.as_ref().expect("menu opens");
        assert!(m.items == vec![MItem::DeleteChat, MItem::DeleteBoth]);
        term.draw(|f| app.draw(f)).unwrap();
        // first click asks, second deletes
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.menu.as_ref().is_some_and(|m| m.confirm));
        while rx.try_recv().is_ok() {}
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.menu.is_none());
        let mut sent = false;
        while let Ok(c) = rx.try_recv() { if let Cmd::DeleteChat(id, _, both) = c { assert_eq!(id, "5"); assert!(!both); sent = true; } }
        assert!(sent);
        app.on_event(Ev::ChatGone("5".into()));
        assert!(app.dms.is_empty() && app.current.is_none());
    }
}

/// yazi as a file picker in its own floating foot window (Hyprland rule "file-picker"); the app keeps running.
/// The chosen path lands in `out`.
fn spawn_picker(out: Arc<Mutex<Option<String>>>, title: &'static str) {
    std::thread::spawn(move || {
        let title_arg = format!("--title={title}");
        let pick = std::env::temp_dir().join(format!("telegram-tui-pick-{}", std::process::id()));
        let _ = fs::remove_file(&pick);
        let home = std::env::var("HOME").unwrap_or_default();
        let yazi = if std::path::Path::new(&format!("{home}/.local/bin/yazi")).exists() { format!("{home}/.local/bin/yazi") } else { "yazi".into() };
        let chooser = format!("--chooser-file={}", pick.display());
        let run = |term: &str| std::process::Command::new(term)
            .args(["--app-id=file-picker", title_arg.as_str(), "-W", "120x32", "-e", &yazi, &chooser, &home])
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .status().is_ok_and(|s| s.success());
        // footclient (the foot server) first, plain foot if no server is running
        if !run("footclient") { let _ = run("foot"); }
        if let Some(path) = fs::read_to_string(&pick).ok().and_then(|t| t.lines().next().map(String::from)).filter(|p| !p.is_empty()) {
            if let Ok(mut p) = out.lock() { *p = Some(path); }
        }
        let _ = fs::remove_file(&pick);
    });
}
