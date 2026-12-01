# macOS WebRTC UDP 文件描述符泄漏（Too many open files）修复复盘

## 现象

macOS 桌面端（`0.3.12-beta+9dbc7b1`，PID 4133）长时间运行并经历多轮手机远程重连后，出现 `Too many open files`（`EMFILE`），导致新连接、本地文件访问及后续网络操作受阻。

## 证据

- 现场样本与 `lsof` 排查（见同批诊断包 `/tmp/codepet-fd.WmjINh/latest.zip` 中的 `logs/code-pet.log`，共 8465 行，PID 4133）：
  - macOS 默认进程软限制 `RLIMIT_NOFILE` 仅 256；现场进程长期持有 213–215 个 UDP socket，其中 162 个本机 UDP 端口对应 43 条已经关闭的 `ipv4-direct` WebRTC offer（另含对应 ~43 个 `srflx` 本地绑定端口，日志仅记录 NAT 映射端口未记录 `rport`，合计约 205 个泄漏 UDP socket）。
  - 全部 63 条 `ipv4-direct` 未打开（`opened=false`）offer 中，有 39 条在 `ice.stats` 中停滞在 `in-progress`/`waiting` 长达 15–52 秒且不推进（例如 `01c1db190b` 从 2s 到 55s 一直停在 `failed=10, in-progress=10`，既未推进也未触发 30s ICE 超时；`f20715d636` 在 `waiting=40, in-progress=40` 停滞 18.6s），加上 7 条在首个 2s 采样前关闭的连接中的约 4 条，与现场 43 条泄漏 offer（其中 41 条含 `invalidOrUnavailableUpdate`，2 条不含：`01c1db190b`、`930f21e73d`）吻合。
  - 同批日志中 `relay` 和 `ipv6-direct` 未观察到上述卡死；无 host 候选的 `ipv4-direct`（`faed9979f6`、`1297e83881`）也未卡死。
- 独立复现实验：
  - macOS 下对绑定后的 `tokio::net::UdpSocket`（`tokio 1.52.3`）构造一次 `EAGAIN`/`WouldBlock` 清除 `WRITABLE` 就绪标记后，再次调用 `UdpSocket::send_to().await` 在 3 秒超时内永久挂起（`Elapsed(())`）。
  - 慢 STUN 收集期间调用 `RTCPeerConnection::close().await` 时，`lsof` 实测每次泄漏 1 个 UDP FD（`gather_candidate_cancel` 在上游 `webrtc-ice 0.14.0` 中未实现）。
- 代码检查确认：
  - `webrtc-util 0.12.0` 的 `Conn::send`/`send_to` 对 `tokio::net::UdpSocket` 直接调用 `.await`，且 `Conn::close` 对 UDP 是 no-op（依赖 `Arc<dyn Conn>` 引用计数归零释放 FD）。
  - `webrtc-ice 0.14.0` 的 `AgentInternal::connectivity_checks` 在 `select!` 外部 `.await` `ai.contact(...)`，`close()` 无法打断卡死的发包协程；且 `close()` 未清空 `agent_conn.checklist`/`selected_pair`/`nominated_pair`，导致滞留协程持续持有全部候选与 UDP socket 引用。
  - `webrtc-ice 0.14.0` 的 `add_candidate()`、`add_remote_candidate()`、`add_pair()` 未检查关闭标志，慢收集晚到的候选在 `close()` 之后仍被注册并保持 `recv_loop` 运行。
  - `codepet-host` 未禁用 ICE mDNS，每条 `RTCPeerConnection` 会额外绑定 1 个 `0.0.0.0:5353` UDP socket；打开等待循环也未监听 DataChannel `Closing|Closed` 或 Peer `Closed|Failed`，导致关闭后任务滞留数十秒。

## 根因

1. **主因（macOS `kqueue` + `tokio::net::UdpSocket::send_to` 永久挂起 + `webrtc-ice` 无法取消）**：
   macOS XNU 内核的 `udp_output()` 绕过 `so->so_snd` 发送缓冲区，而 `mio`/`tokio` 在 `kqueue` 上使用边沿触发 `EV_CLEAR`。当多网卡 `ipv4-direct` 候选对并发发送 STUN 探测触发一次 `EAGAIN`/`WouldBlock` 后，`tokio` 会清除该 socket 的 `WRITABLE` 就绪位，但内核后续不会再次上报 `EVFILT_WRITE`，导致 `UdpSocket::send_to().await` 永久阻塞。由于 `webrtc-ice 0.14.0` 的 `connectivity_checks` 在 `select!` 之外等待 `ai.contact(...)`，`peer.close()` 无法取消该任务；该任务又持有 `pairs` 和 `Arc<AgentInternal>`，最终钉死整条连接的 4 个 host + 1 个 srflx UDP socket 永不释放。
2. **次因（慢收集与关闭竞态）**：
   `webrtc-ice 0.14.0` 的 `close()` 不会取消进行中的 STUN 收集，也未在 `add_candidate`/`add_remote_candidate`/`add_pair` 中拦截已关闭状态，关闭后晚到的候选会泄漏 `recv_loop` 与 UDP FD。
3. **放大因素**：
   - 未关闭 ICE mDNS，导致每条连接多占 1 个 UDP socket；
   - `codepet-host` 打开等待循环未随 peer/channel 关闭及时退出，也未在关闭路径显式等待 `peer.close().await`；
   - macOS 桌面进程启动时沿用系统默认 256 软限制 `RLIMIT_NOFILE`，余量极小。

## 引入历史

未确认单一引入提交；问题源自上游 `webrtc-util 0.12.0`、`webrtc-ice 0.14.0` 与 `tokio` 在 macOS `kqueue` 下的交互缺陷，并在多路并行竞速与重连频率上升后暴露。

## 修复方案

1. **Vendor 并修补 `webrtc-util 0.12.0`**：
   - 在 `crates/vendor/webrtc-util/src/conn/conn_udp.rs` 中，对 `#[cfg(target_os = "macos")]` 的 `tokio::net::UdpSocket` `send`/`send_to` 绕过 `tokio` 的 `EVFILT_WRITE` 就绪缓存，改用非阻塞底层发送加有界短暂退避（`[2, 5, 10]` ms），消除单次 `WouldBlock` 后的永久挂起。
2. **Vendor 并修补 `webrtc-ice 0.14.0`**：
   - 在 `crates/vendor/webrtc-ice/src/agent/agent_internal.rs` 中，将 `connectivity_checks` 内的 `ai.contact(...)` 纳入与 `done_rx.recv()` 的内层 `tokio::select!`，保证 `close()` 可立即取消卡住的连通性检查。
   - 在 `AgentInternal::close()` 中先置位 `agent_conn.done`，再清理候选，并显式清空 `agent_conn.checklist`、`selected_pair`、`nominated_pair`。
   - 在 `add_candidate()`、`add_remote_candidate()`、`add_pair()` 中在持锁状态下检查 `done`，已关闭则立即关闭晚到候选并拒绝入表。
3. **Host WebRTC 生命周期与 mDNS 收紧**：
   - 在 `crates/codepet-host/src/remote/channels/webrtc/path_policy.rs` 禁用 ICE mDNS（`MulticastDnsMode::Disabled`），因为 Host 策略仅接受字面 IP 候选，避免每条连接多绑 1 个 `0.0.0.0:5353` UDP socket。
   - 在 `crates/codepet-host/src/remote/channels/webrtc/mod.rs` 的打开等待循环中监听 `dc.ready_state()`（`Closing | Closed`）与 `peer.connection_state()`（`Closed | Failed`）以立即退出，并在关闭/更新失败路径显式 `await` `peer.close().await`（失败时记录 `peer.close.failed`）。
4. **桌面启动提升 `RLIMIT_NOFILE` 软限制（跨平台统一边界）**：
   - 新增 `src-tauri/src/platform/process_limits.rs`，通过统一接口 `ensure_open_file_limit()` 在 Unix 启动时将软限制提升至最高 `4096`（macOS 额外受 `min(rlim_max, 10240)` 约束以兼容 `RLIM_INFINITY`），非 Unix 为 no-op，并在 `src-tauri/src/lib.rs` 启动阶段调用。

未采用 `UDPNetwork::Muxed` 规避方案：上游 `webrtc-ice`（`agent_gather.rs`）在启用 `Muxed` 时会跳过 `CandidateType::ServerReflexive` 收集，会破坏 IPv4 NAT 打洞。

## 涉及模块

- `crates/vendor/webrtc-util/`（`src/conn/conn_udp.rs`、`UPSTREAM.md`）：修复 macOS `UdpSocket` `send`/`send_to` 在 `EV_CLEAR` 清除可写标记后的永久挂起，并记录上游来源与补丁。
- `crates/vendor/webrtc-ice/`（`src/agent/agent_internal.rs`、`UPSTREAM.md`）：修复 `connectivity_checks` 不可取消、关闭未清理 checklist 以及慢收集与关闭竞态。
- `crates/Cargo.toml`、`crates/Cargo.lock`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`：通过 `[patch.crates-io]` 将两套 workspace 统一指向 vendored 补丁包，并在 `crates/Cargo.toml` 中将 `vendor/*` 加入 `workspace.exclude` 以便独立执行补丁单测。
- `crates/codepet-host/src/remote/channels/webrtc/path_policy.rs`：禁用不需要的 ICE mDNS，减少每条连接的 UDP socket 占用。
- `crates/codepet-host/src/remote/channels/webrtc/mod.rs`：收紧 DataChannel 等待退出条件、显式等待 `peer.close().await`，并补充慢 STUN 收集期间关闭的 UDP FD 回归测试。
- `src-tauri/src/platform/process_limits.rs`、`src-tauri/src/platform/mod.rs`、`src-tauri/src/lib.rs`：在平台模块边界内启动时提升 Unix `RLIMIT_NOFILE` 软限制，提供故障余量。

## 验证结果

- `cargo test -p codepet-host remote::channels::webrtc --lib --manifest-path crates/Cargo.toml -- --nocapture`：17 passed, 0 failed（含新增 `trickle_tests::closing_during_slow_stun_gathering_and_update_errors_releases_udp_sockets`）。
- `cargo test -p codepet-host --lib --manifest-path crates/Cargo.toml`：127 passed, 0 failed, 2 ignored。
- `cargo test -p codepet-host --test remote_lan_listener --manifest-path crates/Cargo.toml`：4 passed, 0 failed, 2 ignored。
- `cargo test --manifest-path crates/vendor/webrtc-util/Cargo.toml --lib conn::conn_udp::tests --target-dir crates/target -- --nocapture`：1 passed（`conn_send_to_does_not_hang_after_cleared_writable_readiness`）。
- `cargo test --manifest-path crates/vendor/webrtc-ice/Cargo.toml --lib agent::agent_internal::close_cleanup_tests --target-dir crates/target -- --nocapture`：2 passed（`close_cancels_stalled_connectivity_checks_and_drops_conn`、`late_add_candidate_after_close_is_rejected_and_dropped`）。
- `TAURI_CONFIG='{"app":{"macOSPrivateApi":false},"bundle":{"resources":[]}}' cargo test --manifest-path src-tauri/Cargo.toml --lib platform::process_limits -- --nocapture`：1 passed（`raises_low_soft_limit_up_to_desired_or_hard_ceiling`）。
- `TAURI_CONFIG='{"app":{"macOSPrivateApi":false},"bundle":{"resources":[]}}' cargo check --manifest-path src-tauri/Cargo.toml --lib`：通过，无新增告警。
- `npm run check:source-size`：通过（`0 violations, 0 review items`）。
- 未运行检查：Windows/Linux 目标交叉编译与长时间真机实网（多网卡 + 连续数十轮切网重连）压测尚未在本次执行。

## 回归防线

- 自动化测试：
  - `webrtc-util`：`conn_send_to_does_not_hang_after_cleared_writable_readiness`（macOS `kqueue` `WouldBlock` 回归）。
  - `webrtc-ice`：`close_cancels_stalled_connectivity_checks_and_drops_conn`、`late_add_candidate_after_close_is_rejected_and_dropped`。
  - `codepet-host`：`closing_during_slow_stun_gathering_and_update_errors_releases_udp_sockets`（基于 `lsof` 校验关闭后 UDP FD 释放）。
  - `src-tauri`：`raises_low_soft_limit_up_to_desired_or_hard_ceiling`。
- 开发规约：见 [WebRTC UDP Socket 生命周期与上游补丁约束](../60-rules/webrtc-udp-socket-lifecycle.md)。

## 规约候选

已升级为开发规约 `knowledge/60-rules/webrtc-udp-socket-lifecycle.md`，覆盖 macOS `kqueue` UDP 发送坑、`webrtc-ice` 取消/清理约束、禁止用 `UDPNetwork::Muxed` 替代修复、mDNS 禁用以及 `RLIMIT_NOFILE` 平台封装边界。

## 未知项

- 未来升级上游 `webrtc` / `webrtc-ice` / `webrtc-util` 版本时，需重新确认上游是否已合并对应的 macOS `send_to` 修复与 `connectivity_checks`/慢收集取消修复，再决定是否移除 `crates/vendor/` 补丁。
- 新版本在真实多网卡 macOS 机器上连续运行数日并通过 `lsof -p <pid> -i UDP` 观察长期稳态 FD 曲线，仍需随发布前实测确认。
