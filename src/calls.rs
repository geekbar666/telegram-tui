// One-to-one Telegram calls (voice + screen sharing) on NTgCalls.
// NTgCalls does the media part (WebRTC, encryption, Opus, mic/speaker/screen through PipeWire);
// this file does Telegram's call signaling over grammers, following tgcalls' p2p.rs:
//   outgoing: getDhConfig → init_exchange → phone.requestCall → (Accepted) exchange_keys → phone.confirmCall → connect
//   incoming: (Requested) phone.receivedCall → [Accept] init_exchange(g_a_hash) → phone.acceptCall → (Call) exchange_keys → connect
// then signaling bytes are pumped both ways (phone.sendSignalingData / updatePhoneCallSignalingData).
use std::time::{Duration, Instant};

use grammers_client::{Client, InvocationError, session::types::{PeerId, PeerRef}, tl};
use ntgcalls::{AudioDescription, ConnectionState, DhConfig, MediaDescription, MediaSource, NTgCalls, RTCServer, StreamMode, VideoDescription};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::backend::{Ev, chat_key};

pub enum CallIn {
    Start(PeerRef, String),
    Accept,
    Decline,
    Hangup,
    Mute(bool),
    Screen(bool),
    Phone(tl::enums::PhoneCall),
    Signal(i64, Vec<u8>),
}

#[derive(Clone, PartialEq, Debug)]
pub enum CallState { Ringing, Calling, Connecting, Active, Ended(String) }

#[derive(Clone)]
pub struct CallUi {
    pub chat: String,
    pub name: String,
    pub state: CallState,
    pub incoming: bool,
    pub since: Option<Instant>,
    pub muted: bool,
    pub screen: bool,
    pub emojis: String,
}

struct Live {
    uid: i64,
    id: i64,
    hash: i64,
    g_a_hash: Vec<u8>,
    ntg: Option<NTgCalls>,
    connected: bool,
    /// signaling that arrived before connect_p2p: handed over right after it
    early: Vec<Vec<u8>>,
    /// mic + speaker attached (done once, after connecting)
    media_set: bool,
    asked: Instant,
    ui: CallUi,
}

type Res<T> = Result<T, String>;

/// every call step goes to ~/.cache/telegram-tui/calls.log (to see where a call gets stuck)
pub fn log(msg: impl AsRef<str>) {
    use std::io::Write;
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/telegram-tui");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("calls.log")) {
        let _ = writeln!(f, "{} {}", chrono::Local::now().format("%H:%M:%S%.3f"), msg.as_ref());
    }
}

fn e(x: impl std::fmt::Display) -> String { x.to_string() }

fn peer(id: i64, hash: i64) -> tl::enums::InputPhoneCall { tl::types::InputPhoneCall { id, access_hash: hash }.into() }

fn protocol() -> tl::enums::PhoneCallProtocol {
    let p = NTgCalls::get_protocol().unwrap_or(ntgcalls::Protocol {
        min_layer: 92, max_layer: 92, udp_p2p: true, udp_reflector: true,
        library_versions: vec!["8.0.0".into(), "9.0.0".into()],
    });
    tl::types::PhoneCallProtocol {
        udp_p2p: p.udp_p2p, udp_reflector: p.udp_reflector, min_layer: p.min_layer, max_layer: p.max_layer,
        library_versions: p.library_versions,
    }.into()
}

fn versions(p: &tl::enums::PhoneCallProtocol) -> Vec<String> {
    let p: tl::types::PhoneCallProtocol = p.clone().into();
    p.library_versions
}

fn servers(conns: &[tl::enums::PhoneConnection]) -> Vec<RTCServer> {
    conns.iter().map(|c| match c {
        tl::enums::PhoneConnection::Webrtc(w) => RTCServer {
            id: w.id as u64, ipv4: w.ip.clone(), ipv6: if w.ipv6.is_empty() { w.ip.clone() } else { w.ipv6.clone() },
            username: w.username.clone(), password: w.password.clone(), port: w.port as u16,
            turn: w.turn, stun: w.stun, tcp: false, peer_tag: vec![],
        },
        tl::enums::PhoneConnection::Connection(c) => RTCServer {
            id: c.id as u64, ipv4: c.ip.clone(), ipv6: if c.ipv6.is_empty() { c.ip.clone() } else { c.ipv6.clone() },
            username: String::new(), password: String::new(), port: c.port as u16,
            turn: false, stun: false, tcp: c.tcp, peer_tag: c.peer_tag.clone(),
        },
    }).collect()
}

async fn dh(client: &Client) -> Res<DhConfig> {
    match client.invoke(&tl::functions::messages::GetDhConfig { version: 0, random_length: 256 }).await.map_err(e)? {
        tl::enums::messages::DhConfig::Config(c) => Ok(DhConfig { g: c.g, p: c.p, random: c.random }),
        tl::enums::messages::DhConfig::NotModified(_) => Err("no DH config from Telegram".into()),
    }
}

/// mic, speaker and screen as NTgCalls wants them (first real device; the "Monitor of …" input is not a mic)
/// the device list, looked up once: asking again during a call (with the GLib loop on for the
/// screen portal) could block and freeze the call
static DEVICES: std::sync::OnceLock<Option<ntgcalls::MediaDevices>> = std::sync::OnceLock::new();

fn devices() -> (Option<AudioDescription>, Option<AudioDescription>, Option<String>) {
    let Some(Some(d)) = DEVICES.get() else { return (None, None, None) };
    let audio = |meta: &str| AudioDescription {
        media_source: MediaSource::Device, sample_rate: 48000, channel_count: 2, input: meta.to_string(),
        keep_open: true, bitrate: None, format: None, max_delay_ms: None,
    };
    let mic = d.microphone.iter().find(|m| !m.metadata.contains(".monitor")).or(d.microphone.first()).map(|m| audio(&m.metadata));
    let spk = d.speaker.first().map(|s| audio(&s.metadata));
    let screen = d.screen.first().map(|s| s.metadata.clone());
    (mic, spk, screen)
}

fn capture(screen: bool) -> MediaDescription {
    let (mic, _, scr) = devices();
    MediaDescription {
        microphone: mic,
        speaker: None,
        camera: None,
        screen: screen.then(|| VideoDescription {
            media_source: MediaSource::Desktop, width: 1280, height: 720, fps: 15,
            // the engine's own screen device (an empty one is rejected as "Invalid device metadata");
            // with the GLib loop running, starting it goes through Hyprland's portal picker
            input: scr.unwrap_or_default(), keep_open: true, format: None,
        }),
    }
}

/// where their voice goes: NTgCalls reuses the `microphone` field for the receive direction
/// (Playback mode); putting the speaker in `speaker` meant we never played them
fn playback() -> MediaDescription {
    let (_, spk, _) = devices();
    MediaDescription { microphone: spk, speaker: None, camera: None, screen: None }
}

/// a fresh engine whose outgoing signaling and connection changes come back to the call loop
fn engine(sig: &UnboundedSender<Vec<u8>>, conn: &UnboundedSender<bool>) -> NTgCalls {
    let mut n = NTgCalls::new();
    let s = sig.clone();
    n.on_signaling_data(move |_, data| { let _ = s.send(data); });
    let c = conn.clone();
    n.on_connection_change(move |_, info| match info.state {
        ConnectionState::Connected => { let _ = c.send(true); }
        ConnectionState::Failed | ConnectionState::Timeout | ConnectionState::Closed => { let _ = c.send(false); }
        ConnectionState::Connecting => {}
    });
    n
}

pub async fn run(client: Client, mut rx: UnboundedReceiver<CallIn>, tx: UnboundedSender<Ev>) {
    // screen sharing asks Hyprland's portal (D-Bus, through GLib) which screen/window to share;
    // without a running GLib loop that request never comes back and no picker shows up
    log(format!("glib loop: {:?}", NTgCalls::enable_glib_loop(true)));
    // look the devices up once, off this loop, with a time limit
    let found = tokio::time::timeout(Duration::from_secs(15), tokio::task::spawn_blocking(|| NTgCalls::get_media_devices().ok())).await;
    let found = found.ok().and_then(|j| j.ok()).flatten();
    log(format!("devices: mics {:?}, speakers {:?}, screens {:?}",
        found.as_ref().map(|d| d.microphone.iter().map(|x| x.name.clone()).collect::<Vec<_>>()),
        found.as_ref().map(|d| d.speaker.iter().map(|x| x.name.clone()).collect::<Vec<_>>()),
        found.as_ref().map(|d| d.screen.len())));
    let _ = DEVICES.set(found);
    let (sig_tx, mut sig_rx) = unbounded_channel::<Vec<u8>>();
    let (conn_tx, mut conn_rx) = unbounded_channel::<bool>();
    let mut live: Option<Live> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        let res: Res<()> = tokio::select! {
            Some(m) = rx.recv() => handle(&client, &mut live, m, &sig_tx, &conn_tx).await,
            Some(data) = sig_rx.recv() => {
                log(format!("signaling out: {} bytes", data.len()));
                if let Some(l) = &live {
                    let _ = client.invoke(&tl::functions::phone::SendSignalingData { peer: peer(l.id, l.hash), data }).await;
                }
                Ok(())
            }
            Some(ok) = conn_rx.recv() => {
                log(format!("connection: {}", if ok { "CONNECTED" } else { "failed/closed" }));
                if ok {
                    if let Some(l) = live.as_mut().filter(|l| l.ui.state != CallState::Active) {
                        l.ui.state = CallState::Active;
                        l.ui.since = Some(Instant::now());
                        let _ = tx.send(Ev::Call(Some(l.ui.clone())));
                    }
                }
                on_connection(&mut live, ok).await
            }
            _ = tick.tick() => {
                // nobody picked up within a minute
                let stale = live.as_ref().is_some_and(|l| l.ui.state == CallState::Calling && l.asked.elapsed() > Duration::from_secs(60));
                if stale { hang_up(&client, &mut live, "no answer", tl::enums::PhoneCallDiscardReason::Missed).await; }
                Ok(())
            }
        };
        if let Err(msg) = res {
            log(format!("ERROR: {msg}"));
            let _ = tx.send(Ev::Error(format!("call: {msg}")));
            hang_up(&client, &mut live, "call failed", tl::enums::PhoneCallDiscardReason::Disconnect).await;
        }
        // ended calls stay on screen for a moment, then go away
        let _ = tx.send(Ev::Call(live.as_ref().map(|l| l.ui.clone())));
        if live.as_ref().is_some_and(|l| matches!(l.ui.state, CallState::Ended(_))) {
            let gone = tx.clone();
            tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(3)).await; let _ = gone.send(Ev::CallGone); });
            live = None;
        }
    }
}

async fn hang_up(client: &Client, live: &mut Option<Live>, why: &str, reason: tl::enums::PhoneCallDiscardReason) {
    if let Some(l) = live.as_mut() {
        if let Some(n) = l.ntg.take() { let _ = n.stop(l.uid).await; }
        let duration = l.ui.since.map_or(0, |s| s.elapsed().as_secs() as i32);
        let _ = client.invoke(&tl::functions::phone::DiscardCall {
            video: false, peer: peer(l.id, l.hash), duration, reason, connection_id: 0,
        }).await;
        l.ui.state = CallState::Ended(why.into());
    }
}

async fn on_connection(live: &mut Option<Live>, ok: bool) -> Res<()> {
    let Some(l) = live.as_mut() else { return Ok(()) };
    if !ok {
        if l.ui.state == CallState::Active || l.ui.state == CallState::Connecting { return Err("connection lost".into()); }
        return Ok(());
    }
    if l.media_set { return Ok(()); }
    l.media_set = true;
    let n = l.ntg.as_ref().ok_or("no engine")?;
    let limit = Duration::from_secs(8);
    let r1 = tokio::time::timeout(limit, n.set_stream_sources(l.uid, StreamMode::Capture, &capture(l.ui.screen))).await
        .unwrap_or_else(|_| Err(ntgcalls::Error { kind: ntgcalls::ErrorKind::MediaDeviceError, message: "timed out setting the mic".into() }));
    let r2 = tokio::time::timeout(limit, n.set_stream_sources(l.uid, StreamMode::Playback, &playback())).await
        .unwrap_or_else(|_| Err(ntgcalls::Error { kind: ntgcalls::ErrorKind::MediaDeviceError, message: "timed out setting the speaker".into() }));
    log(format!("mic → call: {r1:?}, call → speaker: {r2:?}"));
    r1.map_err(e)?;
    r2.map_err(e)?;
    // muted before it connected (while ringing): setting the mic just un-muted it, so mute again
    if l.ui.muted {
        let r = n.mute(l.uid).await;
        log(format!("re-applied mute after connecting: {r:?}"));
    }
    l.ui.emojis = tokio::time::timeout(Duration::from_secs(3), n.get_emojis_fingerprint(l.uid)).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    Ok(())
}

/// keys are exchanged: hand the servers to the engine and start signaling
async fn connect(l: &mut Live, c: &tl::types::PhoneCall) -> Res<()> {
    if l.connected { return Ok(()); }
    let n = l.ntg.as_ref().ok_or("no engine")?;
    let custom = c.custom_parameters.clone().map(|d| { let d: tl::types::DataJson = d.into(); d.data });
    let srv = servers(&c.connections);
    log(format!("connect_p2p: {} servers, versions {:?}, p2p {}", srv.len(), versions(&c.protocol), c.p2p_allowed));
    n.connect_p2p(l.uid, &srv, &versions(&c.protocol), c.p2p_allowed, custom.as_deref()).await.map_err(e)?;
    l.connected = true;
    for d in std::mem::take(&mut l.early) {
        log(format!("signaling in (held): {} bytes", d.len()));
        n.send_signaling_data(l.uid, &d).await.map_err(e)?;
    }
    l.ui.state = CallState::Connecting;
    Ok(())
}

async fn handle(client: &Client, live: &mut Option<Live>, m: CallIn, sig: &UnboundedSender<Vec<u8>>, conn: &UnboundedSender<bool>) -> Res<()> {
    match &m {
        CallIn::Start(p, n) => log(format!("start: calling {n} ({})", p.id.bare_id_unchecked())),
        CallIn::Accept => log("accept pressed"),
        CallIn::Decline => log("decline pressed"),
        CallIn::Hangup => log("hang up pressed"),
        CallIn::Mute(b) => log(format!("mute {b}")),
        CallIn::Screen(b) => log(format!("screen share {b}")),
        CallIn::Phone(pc) => log(format!("update: {}", match pc {
            tl::enums::PhoneCall::Empty(_) => "Empty", tl::enums::PhoneCall::Waiting(_) => "Waiting",
            tl::enums::PhoneCall::Requested(_) => "Requested", tl::enums::PhoneCall::Accepted(_) => "Accepted",
            tl::enums::PhoneCall::Call(_) => "Call (confirmed)", tl::enums::PhoneCall::Discarded(_) => "Discarded",
        })),
        CallIn::Signal(..) => {}
    }
    match m {
        CallIn::Start(pref, name) => {
            if live.is_some() { return Ok(()); }
            let uid = pref.id.bare_id_unchecked();
            let d = dh(client).await?;
            let n = engine(sig, conn);
            n.create_p2p_call(uid).await.map_err(e)?;
            let g_a_hash = n.init_exchange(uid, &d, None).await.map_err(e)?;
            let r = client.invoke(&tl::functions::phone::RequestCall {
                video: false, user_id: pref.into(), random_id: rand::random::<i32>(), g_a_hash, protocol: protocol(),
            }).await.map_err(|x: InvocationError| if x.to_string().contains("USER_PRIVACY_RESTRICTED") { "they don't accept calls from you".to_string() } else { e(x) })?;
            let tl::enums::phone::PhoneCall::Call(pc) = r;
            let (id, hash) = match pc.phone_call {
                tl::enums::PhoneCall::Waiting(w) => (w.id, w.access_hash),
                tl::enums::PhoneCall::Requested(r) => (r.id, r.access_hash),
                _ => return Err("unexpected answer to requestCall".into()),
            };
            *live = Some(Live {
                uid, id, hash, g_a_hash: vec![], ntg: Some(n), connected: false, early: vec![], media_set: false, asked: Instant::now(),
                ui: CallUi { chat: chat_key(pref.id), name, state: CallState::Calling, incoming: false, since: None, muted: false, screen: false, emojis: String::new() },
            });
        }
        CallIn::Phone(pc) => match pc {
            tl::enums::PhoneCall::Requested(r) => {
                if live.is_some() {
                    // already in a call: busy
                    let _ = client.invoke(&tl::functions::phone::DiscardCall { video: false, peer: peer(r.id, r.access_hash), duration: 0, reason: tl::enums::PhoneCallDiscardReason::Busy, connection_id: 0 }).await;
                    return Ok(());
                }
                let _ = client.invoke(&tl::functions::phone::ReceivedCall { peer: peer(r.id, r.access_hash) }).await;
                *live = Some(Live {
                    uid: r.admin_id, id: r.id, hash: r.access_hash, g_a_hash: r.g_a_hash, ntg: None, connected: false, early: vec![], media_set: false, asked: Instant::now(),
                    ui: CallUi { chat: chat_key(PeerId::user_unchecked(r.admin_id)), name: String::new(), state: CallState::Ringing, incoming: true, since: None, muted: false, screen: false, emojis: String::new() },
                });
            }
            tl::enums::PhoneCall::Accepted(a) => {
                // they picked up our call: finish the key exchange and confirm
                let Some(l) = live.as_mut().filter(|l| l.id == a.id && !l.ui.incoming) else { return Ok(()) };
                let n = l.ntg.as_ref().ok_or("no engine")?;
                let auth = n.exchange_keys(l.uid, &a.g_b, 0).await.map_err(e)?;
                log(format!("keys exchanged (caller), fingerprint {}", auth.key_fingerprint));
                let r = client.invoke(&tl::functions::phone::ConfirmCall {
                    peer: peer(l.id, l.hash), g_a: auth.g_a_or_b, key_fingerprint: auth.key_fingerprint, protocol: protocol(),
                }).await.map_err(e)?;
                let tl::enums::phone::PhoneCall::Call(pc) = r;
                if let tl::enums::PhoneCall::Call(c) = pc.phone_call { connect(l, &c).await?; }
                l.ui.state = CallState::Connecting;
            }
            tl::enums::PhoneCall::Call(c) => {
                let Some(l) = live.as_mut().filter(|l| l.id == c.id) else { return Ok(()) };
                if l.ui.incoming && !l.connected {
                    let n = l.ntg.as_ref().ok_or("no engine")?;
                    n.exchange_keys(l.uid, &c.g_a_or_b, c.key_fingerprint).await.map_err(e)?;
                    log("keys exchanged (callee)");
                }
                connect(l, &c).await?;
            }
            tl::enums::PhoneCall::Discarded(d) => {
                if let Some(l) = live.as_mut().filter(|l| l.id == d.id) {
                    if let Some(n) = l.ntg.take() { let _ = n.stop(l.uid).await; }
                    let why = match d.reason {
                        Some(tl::enums::PhoneCallDiscardReason::Busy) => "busy",
                        Some(tl::enums::PhoneCallDiscardReason::Missed) => "missed",
                        _ if l.ui.state == CallState::Ringing => "missed",
                        _ if l.ui.state == CallState::Calling => "declined",
                        _ => "call ended",
                    };
                    l.ui.state = CallState::Ended(why.into());
                }
            }
            _ => {}
        },
        CallIn::Accept => {
            let Some(l) = live.as_mut().filter(|l| l.ui.state == CallState::Ringing) else { return Ok(()) };
            let d = dh(client).await?;
            let n = engine(sig, conn);
            n.create_p2p_call(l.uid).await.map_err(e)?;
            let g_b = n.init_exchange(l.uid, &d, Some(&l.g_a_hash)).await.map_err(e)?;
            l.ntg = Some(n);
            l.ui.state = CallState::Connecting;
            let r = client.invoke(&tl::functions::phone::AcceptCall { peer: peer(l.id, l.hash), g_b, protocol: protocol() }).await.map_err(e)?;
            let tl::enums::phone::PhoneCall::Call(pc) = r;
            if let tl::enums::PhoneCall::Call(c) = pc.phone_call {
                let n = l.ntg.as_ref().ok_or("no engine")?;
                n.exchange_keys(l.uid, &c.g_a_or_b, c.key_fingerprint).await.map_err(e)?;
                connect(l, &c).await?;
            }
            // otherwise the confirmed call arrives as an update
        }
        CallIn::Decline => hang_up(client, live, "declined", tl::enums::PhoneCallDiscardReason::Hangup).await,
        CallIn::Hangup => hang_up(client, live, "call ended", tl::enums::PhoneCallDiscardReason::Hangup).await,
        CallIn::Mute(on) => {
            if let Some(l) = live.as_mut() {
                if let Some(n) = &l.ntg {
                    let r = if on { n.mute(l.uid).await } else { n.unmute(l.uid).await };
                    log(format!("engine {}: {r:?}", if on { "mute" } else { "unmute" }));
                }
                l.ui.muted = on;
            }
        }
        CallIn::Screen(on) => {
            if let Some(l) = live.as_mut().filter(|l| l.ui.state == CallState::Active) {
                let n = l.ntg.as_ref().ok_or("no engine")?;
                // Hyprland asks which screen/window to share (portal) the first time
                if on { log(format!("screen devices: {:?}", NTgCalls::get_media_devices().map(|d| d.screen.iter().map(|x| x.metadata.clone()).collect::<Vec<_>>()))); }
                let r = n.set_stream_sources(l.uid, StreamMode::Capture, &capture(on)).await;
                log(format!("screen share {}: {r:?}", if on { "start" } else { "stop" }));
                // picker cancelled / capture failed: keep the mic going, just no screen
                if let Err(x) = r {
                    let _ = n.set_stream_sources(l.uid, StreamMode::Capture, &capture(false)).await;
                    l.ui.screen = false;
                    return Err(format!("screen share: {x}"));
                }
                if l.ui.muted { let _ = n.mute(l.uid).await; }
                l.ui.screen = on;
            }
        }
        CallIn::Signal(id, data) => {
            if let Some(l) = live.as_mut().filter(|l| l.id == id) {
                match (&l.ntg, l.connected) {
                    (Some(n), true) => { log(format!("signaling in: {} bytes", data.len())); n.send_signaling_data(l.uid, &data).await.map_err(e)?; }
                    _ => { log(format!("signaling in (early, held): {} bytes", data.len())); l.early.push(data); }
                }
            } else {
                log(format!("signaling for unknown call {id}: {} bytes", data.len()));
            }
        }
    }
    Ok(())
}
