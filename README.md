# telegram-tui

A small black & white Telegram client for the terminal (Rust, ratatui), made for foot + Hyprland.
Uses Telegram's official API through `grammers` (a patched copy lives in `vendor/`).

- Chats: Direct Messages / Groups / Channels sidebar, replies, edits, reactions, read receipts, typing.
- Media inline as Sixel: photos, videos/GIFs (autoplay, ffmpeg), stickers (animated via system librlottie),
  profile pictures, voice messages (▶ bar timer, ffmpeg → aplay); click opens a big in-app viewer.
- Right-click a message: Reply, Edit, React, Copy Text, Delete. `+` / `f` sends a file picked with yazi.
- Invite links become cards with a Join button. QR-code or phone login. Settings via ⚙ (bottom left).

Build: `cargo build --release && install -m755 target/release/telegram-tui ~/.local/bin/`

Needs at runtime: ffmpeg, librlottie0-1, aplay, wl-clipboard, yazi + foot (file picker), notify-send.
First run asks for an api_id/api_hash from https://my.telegram.org. Config: `~/.config/telegram-tui`
(login session, never commit it), cache: `~/.cache/telegram-tui`.

## License

MIT, see [LICENSE](LICENSE). `vendor/grammers-client` is a patched copy of [grammers](https://github.com/Lonami/grammers) (MIT OR Apache-2.0, license files included there).
