# ProxyBridge Integration Maintenance (`proxybridge-bundled`)

## 1. Submodule & Core ABI Contract

- **Submodule**: `third-party/ProxyBridge` tracks `suhli/ProxyBridge` branch `verge-integration` (currently pinned to `2cd8996`, based on upstream `v4.4.0_Windows`).
- **Bundled Runtime**: `scripts/portable.ps1` and `.github/workflows/windows-setup.yml` build `third-party/ProxyBridge/Windows` with CMake (`-DWINDIVERT_ROOT=...`) and stage `ProxyBridgeCore.dll`, `WinDivert.dll`, and `WinDivert64.sys` into `resources/proxybridge/`.
- **FFI Compatibility**: `src-tauri/src/application_proxy/engine.rs` loads the 9 required C ABI exports (`ProxyBridge_Start`, `ProxyBridge_Stop`, `ProxyBridge_ApplicationRunning`, `ProxyBridge_ReplaceApplicationRules`, `ProxyBridge_GetApplicationStats`, `ProxyBridge_MatchesProcess`, `ProxyBridge_AddProxyConfig`, `ProxyBridge_EditProxyConfig`, `ProxyBridge_SetLocalBypassPorts`) plus the optional `ProxyBridge_GetEngineState` export (`0=STOPPED`, `1=STARTING`, `2=RUNNING`, `3=STOPPING`, `4=STOP_FAILED`) while preserving the existing `PB_APPLICATION_RULE` and `PB_APPLICATION_STATS` (`Counters`) layouts.
- **Note for CI / Fresh Clones**: `suhli/ProxyBridge` `verge-integration` commit `2cd8996` must be pushed to `origin` before remote CI runs `git submodule update --init`.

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

## 4. Windows Install, Upgrade, and Uninstall Lifecycle (`maintenance.rs`, `proxybridge-hooks.nsh`, `installer.nsi`, `build.rs`)

- **Explicit Bundled Switch (`PROXYBRIDGE_BUNDLED`)**: `src-tauri/build.rs` generates `src-tauri/packages/windows/proxybridge-build-flags.nsh` (`!define PROXYBRIDGE_BUNDLED 1|0`) directly from Cargo feature `proxybridge-bundled` and fails the build if `PROXYBRIDGE_BUNDLED` or `VITE_PROXYBRIDGE_BUNDLED` env vars disagree. `installer.nsi` includes `proxybridge-hooks.nsh` ONLY when `PROXYBRIDGE_BUNDLED == 1`; non-bundled builds never unpack, call, or wait on the maintenance helper and reject any bundled `resources\proxybridge\*` files at NSIS compile time.
- **Unified Maintenance Entrypoint**: Bundled NSIS install, overwrite upgrade, `/UPDATE`, `/P`, `/S`, and uninstall invoke `clash-verge-maint.exe --application-proxy-maintenance <subcommand>` (`prepare-cleanup`, `sync-files`, `cleanup-uninstall`, `release-lock`) staged inside an exclusive per-invocation `$PLUGINSDIR\maint\` directory, verifying extraction/copy success and aborting with non-zero exit status on any failure.
- **Auto-Respawn Pause Gate**: Before cleanup begins, `prepare-cleanup` / `cleanup-uninstall` signal a per-install-directory cross-UAC Windows Named Event (`Global\ClashVerge-AppProxy-Maint-<hash16>`) and write an owner `(PID, creation_time)` lock file under `%ProgramData%\io.github.clash-verge-rev.clash-verge-rev\maint-lock-<hash16>.json` (plus the legacy `$INSTDIR\resources\proxybridge\.maintenance-lock` only when that directory already exists, avoiding directory creation in an emptied `$INSTDIR`). Both failure paths and `.onInstFailed` / `.onGUIEnd` / `un.onUninstFailed` / `un.onGUIEnd` release the lock so failed attempts remain retryable.
- **Strict Ownership-Verified Service & Driver Cleanup**:
  - `run_unified_cleanup_with_ops` runs before uninstall, before calling an existing uninstaller, at the start of `Section Install`, and again right before overwriting files (never skipped when `$INSTDIR` is empty).
  - Order: read-only `PendingFileRenameOperations` / `PendingFileRenameOperations2` check -> graceful exit & confirmed termination of `$INSTDIR` processes -> ownership-verified `clash_verge_service` stop confirmed at `SERVICE_STOPPED` -> ownership-verified `WinDivert` stop (and delete on full uninstall / WinDivert upgrade) confirmed at `SERVICE_STOPPED`.
  - `WinDivert` ownership matches ONLY exact `<INSTDIR>\resources\proxybridge\WinDivert{64,32}.sys` (even when `<INSTDIR>` was emptied on disk); any other install directory or third-party driver is `ForeignOwner` and never touched.
  - Sending `STOP`, remaining in `SERVICE_STOP_PENDING`, missing old EXE on uninstall, or unknown ownership all fail and abort with exact service/file/error diagnostics.
- **Synchronous File Operations Only (No Reboot Queue Writes)**:
  - No `MoveFileExW(..., MOVEFILE_DELAY_UNTIL_REBOOT)` or `Delete /REBOOTOK` / `RMDir /REBOOTOK` fallback is scheduled on ProxyBridge paths.
  - Pre-existing Windows `PendingFileRenameOperations` / `PendingFileRenameOperations2` entries targeting `<INSTDIR>` are inspected read-only (even when targets are missing or SHA-256 matches) and abort with a prompt to reboot first; entries for other directories are ignored and the system queue is never modified.
  - Byte-identical files (SHA-256 match) skip overwrite. All changed targets undergo directory/file exclusive-write preflight before any file is modified, `.new` staging with SHA-256 verification, `.bak` backup retention until ALL replaced targets pass final SHA-256 verification, and explicit rollback error reporting if any rollback step fails.
  - Detailed diagnostics are written to `%TEMP%\clash-verge-proxybridge-maintenance.log`.

## 5. Verification Commands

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
