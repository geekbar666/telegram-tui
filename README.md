# telegram-tui

Simple Telegram TUI for low-performance systems.

A black & white Telegram client that runs in any terminal (Rust, ratatui). Uses Telegram's official
API through `grammers` (a patched copy lives in `vendor/`).

- Chats: Direct Messages / Groups / Channels sidebar, replies, edits, reactions, read receipts, typing.
- Media inline: photos, videos/GIFs (autoplay), stickers (animated too), profile pictures, voice messages;
  click opens a big in-app viewer. Pictures use Sixel/kitty graphics where the terminal supports them
  (foot, kitty, WezTerm, Ghostty) and colored blocks everywhere else.
- Right-click a message: Reply, Edit, React, Copy Text, Delete. `+` / `f` sends a file.
- Calls with screen sharing, invite links as cards with a Join button, QR-code or phone login.
- Settings via ⚙ (bottom left): account (name, username, bio, profile photo), notifications, privacy, sessions.

## Build

```sh
cargo build --release
install -m755 target/release/telegram-tui ~/.local/bin/
```

First run asks for an `api_id` / `api_hash` from https://my.telegram.org (API development tools).
Config and login session: `~/.config/telegram-tui` (never share it). Cache: `~/.cache/telegram-tui`.

## What it uses from your system

Nothing below is required to chat. telegram-tui uses whatever your system already has and skips a
feature quietly if nothing fits:

| For | Uses the first one found |
|---|---|
| Picking a file (`+`, profile photo) | your desktop's file dialog (XDG portal: GNOME, KDE, …) → `zenity` → `kdialog` → `yazi` / `ranger` / `lf` / `nnn` in your terminal (`$TERMINAL`, the system default terminal, kitty, alacritty, foot, …) |
| Clipboard | `wl-clipboard` on Wayland, `xclip` / `xsel` on X11; copying falls back to the terminal's own clipboard (OSC 52) |
| Sound (voice messages, call tones) | `pw-play` (PipeWire), `pacat` / `paplay` (PulseAudio), `aplay` (ALSA) |
| Videos, GIFs, video stickers, voice messages | `ffmpeg` |
| Animated stickers | `librlottie` (Debian/Ubuntu: `librlottie0-1`) |
| Opening files outside the app | your default app (`xdg-open`) |
| Desktop notifications | `notify-send` |

Optional call extras: Telegram Desktop's call sounds and icons in `~/.local/share/telegram-tui/sounds`
and `icons` (not included; without them calls are silent and use text buttons).

## License

MIT, see [LICENSE](LICENSE). `vendor/grammers-client` is a patched copy of [grammers](https://github.com/Lonami/grammers) (MIT OR Apache-2.0, license files included there).
