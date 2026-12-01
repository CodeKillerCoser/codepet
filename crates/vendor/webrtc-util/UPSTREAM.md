# Vendored webrtc-util 0.12.0

Source: https://github.com/webrtc-rs/webrtc (`util/`), crates.io `webrtc-util 0.12.0`
Commit: `a1f8f1919235d8452835852e018efd654f2f8366`
Checksum (crates.io): `d1c0c7e0c8f280f2bbfae442701465777ac07adaf46ce0c5863cd58e13fe472a`

## Local Patch

Only `src/conn/conn_udp.rs` is modified:

- On macOS (`cfg(target_os = "macos")`), `Conn::send` and `Conn::send_to` on
  `tokio::net::UdpSocket` perform non-blocking syscalls with a short bounded
  backoff on `WouldBlock` instead of awaiting tokio's `EVFILT_WRITE`
  readiness. On XNU `kqueue` with `EV_CLEAR`, UDP sends bypass `so->so_snd`,
  so a single `EAGAIN`/`EWOULDBLOCK` clears tokio's cached write readiness
  permanently and causes `UdpSocket::send_to().await` to hang forever.

All other source files and licenses (`LICENSE-MIT`, `LICENSE-APACHE`) are unchanged.
