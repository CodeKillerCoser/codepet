# WebRTC UDP Socket 生命周期与上游补丁约束

## 规则

macOS 上不得在 `webrtc-util` 的 UDP `Conn::send`/`send_to` 中依赖 `tokio::net::UdpSocket` 的 `kqueue` `EVFILT_WRITE` 唤醒来从 `WouldBlock` 恢复；所有 WebRTC ICE 关闭路径必须可立即取消进行中的连通性检查并拒绝关闭后晚到的候选；Host 侧继续禁用 ICE mDNS，且桌面启动的 `RLIMIT_NOFILE` 提升必须收敛在 `src-tauri/src/platform/process_limits.rs`。

## 适用场景

- 修改 `crates/codepet-host/src/remote/channels/webrtc/` 的 peer 生命周期、ICE 策略或诊断逻辑。
- 升级或调整 `crates/Cargo.toml`、`src-tauri/Cargo.toml` 中的 `webrtc` / `webrtc-ice` / `webrtc-util` 依赖与 `[patch.crates-io]`。
- 修改桌面端进程资源限制或平台初始化逻辑。

## 反例

- 升级 `webrtc` 系列依赖时直接删除 `crates/vendor/webrtc-util` 或 `crates/vendor/webrtc-ice` 补丁，未验证 macOS 下单次 `EAGAIN` 后 `UdpSocket::send_to` 是否仍会永久挂起，导致 `ipv4-direct` 候选对再次钉死 UDP FD 并触发 `EMFILE`。
- 为减少 UDP socket 数量改用 `UDPNetwork::Muxed`，导致 `webrtc-ice` 跳过 `srflx` 收集、破坏 IPv4 NAT 打洞。
- 重新开启 ICE mDNS，使每条 `RTCPeerConnection` 多占一个 `0.0.0.0:5353` UDP socket。
- 关闭连接时不显式 `await` `peer.close().await`，或等待 DataChannel 打开时不监听 `Closed`/`Failed` 状态。
- 在业务模块散落 `libc::setrlimit` 平台判断，而不是通过 `platform::process_limits` 统一接口调用。

## 推荐做法

- 保留并同步维护 `crates/Cargo.toml` 与 `src-tauri/Cargo.toml` 中对 `crates/vendor/webrtc-util` 和 `crates/vendor/webrtc-ice` 的 `[patch.crates-io]` 指向；若上游未来修复，必须先用对应单测验证再移除 vendor 补丁。
- 在 `crates/vendor/*/UPSTREAM.md` 保持上游版本、提交哈希与补丁说明同步。
- `PathPolicy::configure` 显式保持 `MulticastDnsMode::Disabled`。
- 关闭或更新失败路径显式 `await` `peer.close().await`，并在出错时通过诊断事件记录 `peer.close.failed`。
- 进程文件描述符软限制提升统一封装在 `src-tauri/src/platform/process_limits.rs`，macOS 受 `min(rlim_max, 10240)` 约束以兼容 `RLIM_INFINITY`。

## 来源

- [macOS WebRTC UDP 文件描述符泄漏修复复盘](../40-runbooks/webrtc-macos-udp-fd-leak.md)
- `crates/vendor/webrtc-util/UPSTREAM.md`
- `crates/vendor/webrtc-ice/UPSTREAM.md`

## 验证方式

- `cargo test --manifest-path crates/vendor/webrtc-util/Cargo.toml --lib conn::conn_udp::tests --target-dir crates/target`
- `cargo test --manifest-path crates/vendor/webrtc-ice/Cargo.toml --lib agent::agent_internal::close_cleanup_tests --target-dir crates/target`
- `cargo test -p codepet-host remote::channels::webrtc --lib --manifest-path crates/Cargo.toml`
- `TAURI_CONFIG='{"app":{"macOSPrivateApi":false},"bundle":{"resources":[]}}' cargo test --manifest-path src-tauri/Cargo.toml --lib platform::process_limits`
- 若测试在 `crates/vendor/*/` 下生成临时 `Cargo.lock`，提交前确认清理且不入库。
