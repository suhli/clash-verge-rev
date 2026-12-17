# ProxyBridge Integration Maintenance (`proxybridge-bundled`)

## 1. Submodule & Core ABI Contract

- **Submodule**: `third-party/ProxyBridge` tracks `suhli/ProxyBridge` branch `verge-integration` (currently pinned to `e9a9c6e`, based on upstream `v4.4.0_Windows`).
- **Bundled Runtime**: `scripts/portable.ps1` and `.github/workflows/windows-setup.yml` build `third-party/ProxyBridge/Windows` with CMake (`-DWINDIVERT_ROOT=...`) and stage `ProxyBridgeCore.dll`, `WinDivert.dll`, and `WinDivert64.sys` into `resources/proxybridge/`.
- **FFI Compatibility**: `src-tauri/src/application_proxy/engine.rs` loads the 9 required C ABI exports (`ProxyBridge_Start`, `ProxyBridge_Stop`, `ProxyBridge_ApplicationRunning`, `ProxyBridge_ReplaceApplicationRules`, `ProxyBridge_GetApplicationStats`, `ProxyBridge_MatchesProcess`, `ProxyBridge_AddProxyConfig`, `ProxyBridge_EditProxyConfig`, `ProxyBridge_SetLocalBypassPorts`) plus the optional `ProxyBridge_GetEngineState` export (`0=STOPPED`, `1=STARTING`, `2=RUNNING`, `3=STOPPING`, `4=STOP_FAILED`) while preserving the existing `PB_APPLICATION_RULE` and `PB_APPLICATION_STATS` (`Counters`) layouts.
- **Note for CI / Fresh Clones**: `suhli/ProxyBridge` `verge-integration` commit `e9a9c6e` must be pushed to `origin` before remote CI runs `git submodule update --init`.

## 2. Rust FFI Lifecycle State Machine (`engine.rs`, `transport.rs`, `mod.rs`)

- **DLL Residency**: `ProxyBridgeCore.dll` is loaded once into a process-lifetime `OnceLock<Result<Api, String>>` inside the elevated helper process (`--application-proxy-helper`) and is never passed to `FreeLibrary` while worker threads could still be active.
- **Explicit States (`EngineState`)**:
  - `Stopped`: Core workers confirmed exited (`ProxyBridge_GetEngineState() == 0` when available).
  - `Running`: Capture active and healthy.
  - `PendingRecovery`: Capture stopped unexpectedly while `Running`; schedules bounded recovery backoff (`2s`, `5s`, `15s`, max 3 attempts; resets after 30s of healthy running) so `snapshot()` never enters a tight restart loop.
  - `StopFailed`: Entered whenever `ProxyBridge_Stop()` fails to confirm `STOPPED`, or when `ProxyBridge_Start()` fails and `ProxyBridge_GetEngineState()` reports incomplete rollback (`!= 0`).
- **Recovery & Safety Invariants**:
  - `stop()` only transitions to `Stopped` after core confirms `STOPPED` and remains **retryable** from `StopFailed` (including on `Request::Shutdown` after a prior failed stop or partial start).
  - `start()` and `apply()` refuse to start or mutate proxy/rule configuration while in `StopFailed` (or while `ProxyBridge_GetEngineState() != 0`).
  - `mod.rs` (`run_tick`, `stop_when_inactive`, `shutdown_with_budget`) never discards helper stop failures; non-`Stopped` `ShutdownOutcome` details are surfaced in `snapshot.error` and published to UI/OSD so failures are never shown as success.

## 3. Core Guarantees & Platform Limitations (from `verge-integration`)

- **Application-Mode Fail-Closed**: Matched `PROXY` rules whose proxy config is missing, invalid, or does not support UDP (HTTP / CHAIN) resolve to `BLOCK` rather than silently falling back to `DIRECT`. Unmatched traffic stays `DIRECT`, and `ProxyBridge_SetLocalBypassPorts` prevents Mihomo/self loopback recursion across both TCP and UDP.
- **UDP Socket Lifecycle & Isolation**: Application mode assigns a dedicated SOCKS5 UDP association per session (never falling back to a shared association). `pb_sockmap.c` tracks UDP `BIND`/`CONNECT`/`CLOSE` + `EndpointId` via `WINDIVERT_LAYER_SOCKET` to immediately invalidate UDP conntrack, `UDP_DIRECT` cache, `pid_cache`, and sessions on socket close or port reuse, and `pb_udp.c` re-validates socket identity before `sendto()`.
- **Platform Limitations**: UDP sockets already bound before `WinDivertOpen(WINDIVERT_LAYER_SOCKET)` start with `endpoint_id == 0` until a subsequent `CONNECT`/`CLOSE` event; if the SOCKET layer cannot open, PID resolution falls back to `GetExtendedUdpTable`.
- **Rule Generation Sync**: `PROCESS_RULE.rule_gen` is stamped under `g_rules_lock` Exclusive and captured atomically into `g_tl_rule_gen` under `g_rules_lock` Shared (strict lock order `g_rules_lock -> g_app_stats_lock`), preventing mixed old-rule / new-generation attribution during concurrent `ProxyBridge_ReplaceApplicationRules`.

## 4. Verification Commands

```powershell
# Rust typecheck + application proxy unit tests (non-admin)
Push-Location src-tauri
cargo check --features proxybridge-bundled --tests
cargo test --features proxybridge-bundled application_proxy
Pop-Location

# Core DLL build from pinned submodule (same CMake invocation as scripts/portable.ps1)
cmake -S third-party/ProxyBridge/Windows -B target/portable/proxybridge-check -G "Visual Studio 17 2022" -A x64 -DWINDIVERT_ROOT=C:/WinDivert-2.2.2-A
cmake --build target/portable/proxybridge-check --config Release --target ProxyBridgeCore --parallel
```
