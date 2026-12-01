# Vendored webrtc-ice 0.14.0

Source: https://github.com/webrtc-rs/webrtc (`ice/`), crates.io `webrtc-ice 0.14.0`
Commit: `a1f8f1919235d8452835852e018efd654f2f8366`
Checksum (crates.io): `69cb13fd1a373e68addc4bba0c8ca058627518e54342583d024bdcbb8ae5d97d`

## Local Patches

Only `src/agent/agent_internal.rs` is modified:

1. `connectivity_checks`: Race `ai.contact(...)` against `done_rx.recv()` so
   `AgentInternal::close()` cancels any in-flight connectivity check instead
   of leaving `connectivity_checks` (and its `Arc<AgentInternal>` / `pairs`)
   pinned forever if a transport write stalls.
2. `AgentInternal::close()`: Set `agent_conn.done = true` before candidate
   teardown, and clear `agent_conn.checklist`, `agent_conn.selected_pair`, and
   `nominated_pair` so closed agents release all local candidate `UdpSocket`
   references immediately.
3. `AgentInternal::add_candidate()` & `add_remote_candidate()`: Reject and
   close late candidates gathered or applied after `close()` has begun,
   eliminating the gather-vs-close race where a late candidate spawns an
   untracked `recv_loop` holding its UDP socket forever.

All other source files and licenses (`LICENSE-MIT`, `LICENSE-APACHE`) are unchanged.
