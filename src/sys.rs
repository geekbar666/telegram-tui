//! Talking to the rest of the system with whatever it already has: the desktop's own file dialog,
//! the user's terminal, their clipboard tool, their audio player. Nothing here is required:
//! every helper tries the common options in order and fails quietly if none is installed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// is `cmd` an executable on PATH (or a path to one)?
pub fn has(cmd: &str) -> bool {
    if cmd.contains('/') { return is_exec(Path::new(cmd)); }
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| is_exec(&d.join(cmd))))
}
fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
fn quiet(c: &mut Command) -> &mut Command { c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()) }
fn wayland() -> bool { std::env::var_os("WAYLAND_DISPLAY").is_some() }

/// where our own data lives ($XDG_DATA_HOME/telegram-tui, usually ~/.local/share/telegram-tui)
pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share"))
        .join("telegram-tui")
}

// ------------------------------------------------------------------ clipboard

/// copy text: wl-copy (Wayland), xclip / xsel (X11), else the terminal's own clipboard (OSC 52)
pub fn copy_text(text: &str) -> bool {
    let tools: &[(&str, &[&str])] = if wayland() {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"])]
    } else {
        &[("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"]), ("wl-copy", &[])]
    };
    for (cmd, args) in tools {
        if !has(cmd) { continue; }
        let Ok(mut child) = Command::new(cmd).args(*args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { continue };
        if let Some(mut i) = child.stdin.take() { let _ = i.write_all(text.as_bytes()); }
        if child.wait().is_ok_and(|s| s.success()) { return true; }
    }
    // OSC 52: most terminals (kitty, foot, alacritty, wezterm, ghostty, xterm, tmux with set-clipboard) put this on the clipboard
    let mut out = std::io::stdout();
    out.write_all(format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).as_bytes()).is_ok() && out.flush().is_ok()
}

/// the clipboard's content types (MIME), e.g. ["image/png", "text/plain"]
pub fn paste_types() -> Vec<String> {
    let out = if wayland() && has("wl-paste") { run_out("wl-paste", &["--list-types"]) }
        else if has("xclip") { run_out("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"]) }
        else { None };
    match out {
        Some(o) => String::from_utf8_lossy(&o).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
        None => if paste_text().is_some() { vec!["text/plain".into()] } else { vec![] },
    }
}
/// clipboard content of one type
pub fn paste(mime: &str) -> Option<Vec<u8>> {
    if wayland() && has("wl-paste") { return run_out("wl-paste", &["--type", mime]); }
    if has("xclip") { return run_out("xclip", &["-selection", "clipboard", "-t", mime, "-o"]); }
    None
}
/// clipboard text
pub fn paste_text() -> Option<String> {
    let o = if wayland() && has("wl-paste") { run_out("wl-paste", &["--no-newline"]) }
        else if has("xclip") { run_out("xclip", &["-selection", "clipboard", "-o"]) }
        else if has("xsel") { run_out("xsel", &["--clipboard", "--output"]) }
        else { None }?;
    Some(String::from_utf8_lossy(&o).into_owned())
}
fn run_out(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
    Command::new(cmd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success()).map(|o| o.stdout)
}
fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 { s.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' }); }
    }
    s
}

// ------------------------------------------------------------------ sound, opening, notifications

/// a player for raw 48 kHz stereo s16le on stdin: PipeWire, PulseAudio or ALSA, whichever is there
pub fn pcm_player() -> Option<Command> {
    let opts: [(&str, &[&str]); 4] = [
        ("pw-play", &["--format", "s16", "--rate", "48000", "--channels", "2", "-"]),
        ("pacat", &["--playback", "--raw", "--format=s16le", "--rate=48000", "--channels=2"]),
        ("paplay", &["--raw", "--format=s16le", "--rate=48000", "--channels=2"]),
        ("aplay", &["-q", "-f", "S16_LE", "-r", "48000", "-c", "2", "-"]),
    ];
    let (cmd, args) = opts.into_iter().find(|(c, _)| has(c))?;
    let mut c = Command::new(cmd);
    c.args(args);
    Some(c)
}

/// open a file in the user's default app
pub fn open(path: &Path) -> bool {
    for (cmd, args) in [("xdg-open", &[][..]), ("gio", &["open"][..]), ("mpv", &[][..])] {
        if has(cmd) && quiet(Command::new(cmd).args(args).arg(path)).spawn().is_ok() { return true; }
    }
    false
}

/// a desktop notification, if the system has notify-send
pub fn notify(args: &[&str]) {
    if has("notify-send") { let _ = quiet(Command::new("notify-send").args(args)).spawn(); }
}

/// ffmpeg on PATH (videos, voice messages, video stickers, call sounds)
pub fn ffmpeg() -> Option<&'static str> { has("ffmpeg").then_some("ffmpeg") }

// ------------------------------------------------------------------ file picker

/// let the user pick one file; blocks (run it on a thread). In order: the desktop's own file dialog
/// (XDG portal: GNOME/KDE/whatever the desktop set up), zenity, kdialog, then a terminal file manager
/// (yazi, ranger, lf, nnn) in the user's terminal.
pub fn pick_file(title: &str) -> Result<String, String> {
    if let Some(p) = portal_pick(title) { return p.ok_or_else(|| "cancelled".into()); }
    if has("zenity") { return dialog("zenity", &["--file-selection", &format!("--title={title}")]); }
    if has("kdialog") {
        let home = std::env::var("HOME").unwrap_or_default();
        return dialog("kdialog", &["--title", title, "--getopenfilename", &home]);
    }
    terminal_pick(title)
}

/// Some(Some(path)) picked, Some(None) cancelled, None = no portal
fn portal_pick(title: &str) -> Option<Option<String>> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    rt.block_on(async {
        use ashpd::desktop::file_chooser::SelectedFiles;
        let req = tokio::time::timeout(std::time::Duration::from_secs(3),
            SelectedFiles::open_file().title(title).modal(true).multiple(false).send()).await.ok()?.ok()?;
        Some(match req.response() {
            Ok(files) => files.uris().first().and_then(|u| file_uri_path(u.as_str())),
            Err(_) => None,
        })
    })
}
fn file_uri_path(u: &str) -> Option<String> {
    let p = u.strip_prefix("file://")?;
    let b = p.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&p[i + 1..i + 3], 16) { out.push(v); i += 3; continue; }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}
fn dialog(cmd: &str, args: &[&str]) -> Result<String, String> {
    let o = Command::new(cmd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().map_err(|e| e.to_string())?;
    let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if o.status.success() && !p.is_empty() { Ok(p) } else { Err("cancelled".into()) }
}

/// a terminal file manager in its own terminal window
fn terminal_pick(title: &str) -> Result<String, String> {
    let pick = std::env::temp_dir().join(format!("telegram-tui-pick-{}", std::process::id()));
    let _ = std::fs::remove_file(&pick);
    let pk = pick.display().to_string();
    let home = std::env::var("HOME").unwrap_or_default();
    let fm: Vec<String> = if has("yazi") { vec!["yazi".into(), format!("--chooser-file={pk}"), home] }
        else if has("ranger") { vec!["ranger".into(), format!("--choosefile={pk}"), home] }
        else if has("lf") { vec!["lf".into(), "-selection-path".into(), pk.clone(), home] }
        else if has("nnn") { vec!["nnn".into(), "-p".into(), pk.clone(), home] }
        else { return Err("no file picker found: install an XDG desktop portal, zenity, kdialog, or yazi/ranger/lf/nnn".into()) };
    let term = terminal().ok_or("no terminal found to show the file manager in (set $TERMINAL)")?;
    let mut c = Command::new(&term.0);
    // foot: float it on tiling setups that have a rule for this app-id
    if term.0.ends_with("foot") || term.0.ends_with("footclient") { c.args(["--app-id=file-picker", &format!("--title={title}")]); }
    let _ = quiet(c.args(&term.1).args(&fm)).status();
    let got = std::fs::read_to_string(&pick).ok().and_then(|t| t.lines().next().map(String::from)).filter(|p| !p.is_empty());
    let _ = std::fs::remove_file(&pick);
    got.ok_or_else(|| "cancelled".into())
}

/// the user's terminal and the arguments that come before the command: $TERMINAL, the system
/// default (x-terminal-emulator), then common ones
fn terminal() -> Option<(String, Vec<String>)> {
    let exec_flag = |t: &str| -> Vec<String> {
        let name = t.rsplit('/').next().unwrap_or(t);
        match name {
            "kitty" | "footclient" | "foot" => vec![],
            "wezterm" => vec!["start".into(), "--".into()],
            "gnome-terminal" | "kgx" | "ptyxis" => vec!["--".into()],
            "xfce4-terminal" | "terminator" => vec!["-x".into()],
            _ => vec!["-e".into()],   // alacritty, konsole, ghostty, xterm, urxvt, st, x-terminal-emulator, ...
        }
    };
    if let Ok(t) = std::env::var("TERMINAL") {
        let t = t.trim().to_string();
        if !t.is_empty() && has(&t) { let f = exec_flag(&t); return Some((t, f)); }
    }
    let foot_server = std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|r| Path::new(&r).join("foot.sock").exists());
    let mut list = vec!["x-terminal-emulator", "kitty", "alacritty", "wezterm", "ghostty", "foot", "konsole", "gnome-terminal", "kgx", "xfce4-terminal", "xterm"];
    if foot_server { list.insert(0, "footclient"); }
    list.into_iter().find(|t| has(t)).map(|t| (t.to_string(), exec_flag(t)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"hello world"), "aGVsbG8gd29ybGQ=");
    }
    #[test]
    fn file_uris_decode() {
        assert_eq!(file_uri_path("file:///home/a/My%20Pic.png").as_deref(), Some("/home/a/My Pic.png"));
        assert_eq!(file_uri_path("https://x").as_deref(), None);
    }
}
