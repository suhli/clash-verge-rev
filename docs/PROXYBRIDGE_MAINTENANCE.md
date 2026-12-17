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

## 4. Windows Install, Upgrade, and Uninstall Lifecycle (`maintenance.rs`, `proxybridge-hooks.nsh`, `installer.nsi`)

- **Unified Maintenance Entrypoint**: NSIS install, overwrite upgrade, `/UPDATE` passive update, and uninstall all invoke `clash-verge.exe --application-proxy-maintenance <subcommand>` (`prepare-cleanup`, `sync-files`, `cleanup-uninstall`, `release-lock`) extracted into `$PLUGINSDIR` / `$TEMP` before Tauri/WebView2 or `ProxyBridgeCore.dll`/`WinDivert.dll` are loaded.
- **Auto-Respawn Pause Gate**: Before cleanup begins, `prepare-cleanup` signals a per-install-directory cross-UAC Windows Named Event (`Global\ClashVerge-AppProxy-Maint-<hash16>`) and records the NSIS owner `(PID, creation_time)` in `resources\proxybridge\.maintenance-lock` (auto-invalidated if NSIS crashes or exits). Both the unelevated main app (`mod.rs`) and the elevated helper (`transport.rs::serve_with_engine_and_pause`) observe this pause, refuse to spawn new helpers, and run graceful `ProxyBridge_Stop()`.
- **Ownership-Verified WinDivert & Service Cleanup**: WinDivert 2.2.2 registers kernel service `WinDivert` pointing to `<INSTDIR>\resources\proxybridge\WinDivert64.sys` and does not stop the service on `WinDivertClose()`. `Section Install` always stops any running `clash_verge_service` via `SimpleSC::StopService` and runs `prepare-cleanup` (even when `$INSTDIR` was already emptied by a prior uninstall). `maintenance.rs` opens SCM read-only first, normalizes `lpBinaryPathName`, and stops/deletes `WinDivert` only when it belongs to `<INSTDIR>\resources\proxybridge\WinDivert{64,32}.sys` or points to an orphaned removed `...\resources\proxybridge\WinDivert{64,32}.sys` path; active third-party or portable installations are never stopped or deleted.
- **SHA-256 Skip & Compatibility-Group Replacement**:
  - `installer.nsi` stages `resources\proxybridge\*` into `$PLUGINSDIR\proxybridge-stage\` via `InstallResourceFile` instead of directly overwriting `$INSTDIR\resources\proxybridge\*`.
  - `sync-files` compares SHA-256 of staged vs installed files (`clash-verge.exe`, `ProxyBridgeCore.dll`, `WinDivert.dll`, `WinDivert64.sys`). Byte-identical files are skipped without deletion or write access, allowing zero-reboot upgrades whenever WinDivert binaries are unchanged.
  - When any file changes (including WinDivert DLL/SYS version upgrades), `sync-files` performs a preflight exclusive-write check with bounded retries across all changed files before modifying any target, swaps atomically via `.new`/`.bak` with full rollback on error, and re-verifies SHA-256.
- **Reboot Fallback & Mixed-Version Prevention**:
  - If any changed file remains locked after retries (e.g., an external process holds a handle to our loaded `WinDivert` driver), `sync-files` defers **all** changed files together via `MoveFileExW(..., MOVEFILE_DELAY_UNTIL_REBOOT | MOVEFILE_REPLACE_EXISTING)`, writes `resources\proxybridge\.pending-reboot.json` with expected SHA-256 digests, and exits with code `30`.
  - NSIS sets `SetRebootFlag true`, disables Finish-page / `/R` auto-launch, and prompts the user to reboot. Before reboot, `application_proxy` checks `.pending-reboot.json` and refuses to start mixed old/new components; after reboot, matching on-disk hashes automatically clear the sentinel.
  - Detailed diagnostics (PIDs, service state, file paths, Win32 error codes) are written to `%TEMP%\clash-verge-proxybridge-maintenance.log`.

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
