# vendor/grammers-client

A copy of [grammers-client](https://github.com/Lonami/grammers) 0.12.0 (MIT OR Apache-2.0),
used through `[patch.crates-io]` in `../Cargo.toml`. Changes, all marked `telegram-tui patch`:

- `client/auth.rs`: `LoginToken` keeps where the code was sent (`sent`/`next`), `resend_login_code`,
  sign-in with email codes, and QR-code login (`qr_login_poll`, `QrLogin`).
- `client/mod.rs`: exports `QrLogin`.
- `client/files.rs`: parallel downloads from 1 MB (was 10 MB) with 8 workers (was 4).
